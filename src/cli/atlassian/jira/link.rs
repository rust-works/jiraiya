//! CLI commands for JIRA issue links.

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};

use std::io::{self, BufRead, Write};

use crate::atlassian::adf_validated::{body_to_validated_adf, ValidatedAdfDocument};
use crate::atlassian::client::{
    confluence_remote_link_application, confluence_remote_link_global_id, issue_link_body,
    remote_issue_link_body, AtlassianClient,
};
use crate::atlassian::comment_body::check_comment_body;
use crate::atlassian::jira_marks::check_marks;
use crate::atlassian::jira_types::{
    JiraIssueLink, JiraLinkType, JiraRemoteIssueLink, JiraRemoteIssueLinkApplication,
    CONFLUENCE_DEFAULT_RELATIONSHIP,
};
use crate::atlassian::request_url::path_segment;
use crate::cli::atlassian::format::{print_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::jira::comment_audience::check_link_comment;
use crate::cli::atlassian::jira::visibility::Caller;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_println, safe_writeln};

/// Manages JIRA issue links.
#[derive(Parser)]
pub struct LinkCommand {
    /// The link subcommand to execute.
    #[command(subcommand)]
    pub command: LinkSubcommands,
}

/// Link subcommands.
#[derive(Subcommand)]
pub enum LinkSubcommands {
    /// Lists links on a JIRA issue (mirrors the `jira_link_list` MCP tool).
    List(ListLinksCommand),
    /// Lists available issue link types (mirrors the `jira_link_types` MCP tool).
    Types(TypesCommand),
    /// Creates a link between two issues (mirrors the `jira_link_create` MCP tool).
    Create(CreateLinkCommand),
    /// Removes an issue link by ID (mirrors the `jira_link_remove` MCP tool).
    Remove(RemoveLinkCommand),
    /// Sets or removes an issue's parent — Epic → Story or Story → Sub-task (mirrors the `jira_link_parent` MCP tool).
    #[command(alias = "epic")]
    Parent(ParentLinkCommand),
    /// Manages remote (external URL) issue links.
    Remote(RemoteLinkCommand),
    /// Links a Confluence page to a JIRA issue so it appears in the Confluence pages panel (mirrors the `jira_link_confluence` MCP tool).
    Confluence(LinkConfluenceCommand),
}

impl LinkCommand {
    /// Executes the link command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            LinkSubcommands::List(cmd) => cmd.execute().await,
            LinkSubcommands::Types(cmd) => cmd.execute().await,
            LinkSubcommands::Create(cmd) => cmd.execute().await,
            LinkSubcommands::Remove(cmd) => cmd.execute().await,
            LinkSubcommands::Parent(cmd) => cmd.execute().await,
            LinkSubcommands::Remote(cmd) => cmd.execute().await,
            LinkSubcommands::Confluence(cmd) => cmd.execute().await,
        }
    }
}

/// Lists links on a JIRA issue.
#[derive(Parser)]
pub struct ListLinksCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListLinksCommand {
    /// Fetches and displays issue links.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_list_links(&client, &self.key, &self.output).await
    }
}

/// Lists available issue link types.
#[derive(Parser)]
pub struct TypesCommand {
    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl TypesCommand {
    /// Fetches and displays link types.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_link_types(&client, &self.output).await
    }
}

/// Creates a link between two issues.
#[derive(Parser)]
pub struct CreateLinkCommand {
    /// Link type name (e.g., "Blocks", "Clones").
    #[arg(long, value_name = "TYPE")]
    pub r#type: String,

    /// Source issue key (e.g., for "Blocks": the issue doing the blocking).
    /// Also takes the issue's URL.
    #[arg(long, value_parser = pasted_url::issue_key)]
    pub inward: String,

    /// Target issue key (e.g., for "Blocks": the issue being blocked). Also takes the issue's URL.
    #[arg(long, value_parser = pasted_url::issue_key)]
    pub outward: String,

    /// Add a comment (JFM markdown) with the link, in the same request. Jira
    /// adds it to the `--inward` issue. Running the command again adds the
    /// comment again, even when the link exists, and Jira may create the link
    /// though it refuses the comment. On a Jira Service Management project the
    /// comment is public, which is warned of.
    #[arg(long, value_name = "JFM")]
    pub comment: Option<String>,

    /// Prints the request that would create the link without sending it. With
    /// `--comment`, reads the project types of both issues, and warns as the
    /// command would.
    #[arg(long)]
    pub dry_run: bool,
}

impl CreateLinkCommand {
    /// Creates the issue link.
    pub async fn execute(self) -> Result<()> {
        // Read first, so that a blank or unsendable comment is refused before
        // any request.
        let link = NewLink::new(
            &self.r#type,
            &self.inward,
            &self.outward,
            self.comment.as_deref(),
            Caller::Cli,
        )?;
        let (client, _instance_url) = create_client()?;
        run_create_link(&client, &link, self.dry_run, &mut io::stdout()).await
    }
}

/// A link to make between two issues, with the comment to send with it when
/// there is one: `jira link create` and MCP `jira_link_create`.
#[derive(Debug)]
pub(crate) struct NewLink<'a> {
    link_type: &'a str,
    inward: &'a str,
    outward: &'a str,
    comment: Option<ValidatedAdfDocument>,
}

/// What a dry run of a [`NewLink`] shows.
#[derive(Debug)]
pub(crate) struct LinkPreview {
    /// The issue the comment would be added to, when there is one.
    pub(crate) commented: Option<String>,
    /// The path the `POST` would go to.
    pub(crate) path: String,
    /// The request body.
    pub(crate) body: serde_json::Value,
}

impl<'a> NewLink<'a> {
    /// The link of type `link_type` between `inward` and `outward`, with the
    /// comment `comment` (JFM) of `caller`; an empty one is no comment.
    ///
    /// # Errors
    ///
    /// When the comment is otherwise blank (see [`check_comment_body`]), or is
    /// not one Jira takes.
    pub(crate) fn new(
        link_type: &'a str,
        inward: &'a str,
        outward: &'a str,
        comment: Option<&str>,
        caller: Caller,
    ) -> Result<Self> {
        let comment = comment
            .filter(|text| !text.is_empty())
            .map(body_to_validated_adf)
            .transpose()?;
        if let Some(adf) = &comment {
            check_comment_body(adf, caller.either("`--comment`", "`comment`"))?;
            check_marks(adf)?;
        }
        Ok(Self {
            link_type,
            inward,
            outward,
            comment,
        })
    }

    /// The issue the comment goes to, the inward one, when there is a
    /// comment (see [`AtlassianClient::create_issue_link_with_comment`]).
    pub(crate) fn commented(&self) -> Option<&'a str> {
        self.comment.as_ref().map(|_| self.inward)
    }

    /// Before the link: with a comment, warns when customers may see it, and
    /// fails when that cannot be told (see [`check_link_comment`]). A link
    /// without one reads nothing.
    async fn check(&self, client: &AtlassianClient, caller: Caller) -> Result<()> {
        if self.comment.is_none() {
            return Ok(());
        }
        check_link_comment(client, self.inward, self.outward, caller)
            .await
            .context("the link was not created and the comment was not added")
    }

    /// Checks and creates the link.
    pub(crate) async fn create(&self, client: &AtlassianClient, caller: Caller) -> Result<()> {
        self.check(client, caller).await?;
        match &self.comment {
            Some(comment) => {
                client
                    .create_issue_link_with_comment(
                        self.link_type,
                        self.inward,
                        self.outward,
                        comment,
                    )
                    .await
            }
            None => {
                client
                    .create_issue_link(self.link_type, self.inward, self.outward)
                    .await
            }
        }
    }

    /// Checks the link as [`Self::create`] does, and returns what creating it
    /// would send, without sending it.
    pub(crate) async fn preview(
        &self,
        client: &AtlassianClient,
        caller: Caller,
    ) -> Result<LinkPreview> {
        let body = issue_link_body(
            self.link_type,
            self.inward,
            self.outward,
            self.comment.as_ref(),
        )?;
        self.check(client, caller).await?;
        Ok(LinkPreview {
            commented: self.commented().map(str::to_string),
            path: client.jira_api_path("issueLink"),
            body,
        })
    }
}

/// Removes an issue link by ID.
#[derive(Parser)]
pub struct RemoveLinkCommand {
    /// Link ID to remove.
    #[arg(long)]
    pub link_id: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be removed without removing it. Reads the link to
    /// name it.
    #[arg(long)]
    pub dry_run: bool,
}

impl RemoveLinkCommand {
    /// Removes the issue link.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let mut reader = crate::cli::confirm::stdin_reader();
        let mut writer = io::stdout();
        self.execute_with_io(&client, &mut reader, &mut writer)
            .await
    }

    /// Inner form taking explicit client and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        client: &AtlassianClient,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        path_segment("link ID", &self.link_id)?;
        // Read the link first, so the prompt and the dry run name it and a
        // missing ID fails here (rust-works/jiraiya#490). `--force` alone
        // skips it, as it skips the prompt.
        let target = if !self.force || self.dry_run {
            client.issue_link_delete_target(&self.link_id).await?
        } else {
            format!("link {}", self.link_id)
        };
        let prompt = format!("Remove {target}? [y/N] ");
        let dry_run_message = format!("Would remove {target}.");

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
            GuardOutcome::Proceed => {
                client.remove_issue_link(&self.link_id).await?;
                safe_writeln!(writer, "Removed link {}.", self.link_id)?;
                Ok(())
            }
            GuardOutcome::Cancelled | GuardOutcome::DryRun => Ok(()),
        }
    }
}

/// Sets or removes an issue's parent (e.g., Epic → Story or Story → Sub-task).
#[derive(Parser)]
pub struct ParentLinkCommand {
    /// Parent issue key (e.g., the epic). Accepts `--epic` as an alias.
    /// Required unless `--remove` is given. Also takes the issue's URL.
    #[arg(
        long,
        alias = "epic",
        required_unless_present = "remove",
        conflicts_with = "remove",
        value_parser = pasted_url::issue_key,
    )]
    pub parent: Option<String>,

    /// Child issue key to place under the parent. Accepts `--issue` as an alias.
    /// Also takes the issue's URL.
    #[arg(long, alias = "issue", value_parser = pasted_url::issue_key)]
    pub child: String,

    /// Removes the child's parent instead of setting one, taking a story out
    /// of its epic. A sub-task's parent cannot be removed.
    #[arg(long)]
    pub remove: bool,
}

impl ParentLinkCommand {
    /// Sets or removes the parent of the child issue.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_parent_link(&client, self.parent.as_deref(), &self.child).await
    }
}

/// Manages JIRA remote (external URL) issue links.
#[derive(Parser)]
pub struct RemoteLinkCommand {
    /// The remote-link subcommand to execute.
    #[command(subcommand)]
    pub command: RemoteLinkSubcommands,
}

/// Remote link subcommands.
#[derive(Subcommand)]
pub enum RemoteLinkSubcommands {
    /// Lists remote (external URL) links on a JIRA issue (mirrors the `jira_link_remote_list` MCP tool).
    List(ListRemoteLinksCommand),
    /// Adds a remote (external URL) link to a JIRA issue (mirrors the `jira_link_remote_create` MCP tool).
    Create(CreateRemoteLinkCommand),
    /// Deletes a remote (external URL) link from a JIRA issue (mirrors the `jira_link_remote_delete` MCP tool).
    Delete(DeleteRemoteLinkCommand),
}

impl RemoteLinkCommand {
    /// Executes the remote-link command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            RemoteLinkSubcommands::List(cmd) => cmd.execute().await,
            RemoteLinkSubcommands::Create(cmd) => cmd.execute().await,
            RemoteLinkSubcommands::Delete(cmd) => cmd.execute().await,
        }
    }
}

/// Lists remote (external URL) links on a JIRA issue.
#[derive(Parser)]
pub struct ListRemoteLinksCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListRemoteLinksCommand {
    /// Fetches and displays remote issue links.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_list_remote_links(&client, &self.key, &self.output).await
    }
}

/// Adds a remote (external URL) link to a JIRA issue.
#[derive(Parser)]
pub struct CreateRemoteLinkCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// External URL to link to.
    #[arg(long)]
    pub url: String,

    /// Link title (display text).
    #[arg(long)]
    pub title: String,

    /// Optional summary shown under the title.
    #[arg(long)]
    pub summary: Option<String>,

    /// Optional relationship label (e.g., "relates to", "causes").
    #[arg(long)]
    pub relationship: Option<String>,

    /// Optional global ID. Reusing an existing global ID updates that link
    /// instead of creating a duplicate, and the update replaces every field: a
    /// summary or relationship not given again is removed.
    #[arg(long)]
    pub global_id: Option<String>,

    /// Optional application type (e.g., `com.atlassian.confluence`).
    #[arg(long)]
    pub application_type: Option<String>,

    /// Optional application display name (e.g., `System Confluence`).
    #[arg(long)]
    pub application_name: Option<String>,
}

impl CreateRemoteLinkCommand {
    /// Creates the remote link.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_create_remote_link(&client, &self, &mut io::stdout()).await
    }
}

/// Creates (or, for an existing global ID, updates) a remote link, and says
/// which Jira did.
async fn run_create_remote_link(
    client: &AtlassianClient,
    cmd: &CreateRemoteLinkCommand,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let application = if cmd.application_type.is_some() || cmd.application_name.is_some() {
        Some(JiraRemoteIssueLinkApplication {
            app_type: cmd.application_type.clone(),
            name: cmd.application_name.clone(),
        })
    } else {
        None
    };
    let link = client
        .create_remote_issue_link_with_application(
            &cmd.key,
            &cmd.url,
            &cmd.title,
            cmd.summary.as_deref(),
            cmd.relationship.as_deref(),
            cmd.global_id.as_deref(),
            application.as_ref(),
        )
        .await?;
    if link.updated {
        safe_writeln!(
            writer,
            "Updated remote link {} on {}: a link with this global ID already existed, and the \
             update replaced all of its fields.",
            link.id,
            cmd.key
        )?;
    } else {
        safe_writeln!(writer, "Added remote link {} to {}.", link.id, cmd.key)?;
    }
    Ok(())
}

/// Links a Confluence page to a JIRA issue.
#[derive(Parser)]
pub struct LinkConfluenceCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Confluence page ID (e.g., 123456). Also takes the page's URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub page: String,

    /// Override the link title (defaults to the Confluence page's title).
    #[arg(long)]
    pub title: Option<String>,

    /// Optional summary shown under the title.
    #[arg(long)]
    pub summary: Option<String>,

    /// Relationship label (defaults to "Wiki Page").
    #[arg(long)]
    pub relationship: Option<String>,

    /// Confluence application link UUID for the global ID (`appId=<id>&pageId=<page>`).
    /// Omit to use `pageId=<page>`.
    #[arg(long)]
    pub app_id: Option<String>,

    /// Application display name (defaults to "System Confluence").
    #[arg(long)]
    pub application_name: Option<String>,

    /// Prints the request that would create the link without sending it.
    /// Reads the Confluence page to resolve its URL and title.
    #[arg(long)]
    pub dry_run: bool,
}

impl LinkConfluenceCommand {
    /// Resolves the Confluence page and links it to the JIRA issue.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_link_confluence(&client, &self, &mut io::stdout()).await
    }
}

/// Resolves a Confluence page and creates (or updates) its native remote link
/// on a JIRA issue.
async fn run_link_confluence(
    client: &AtlassianClient,
    cmd: &LinkConfluenceCommand,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let mut target = client.resolve_confluence_page_link(&cmd.page).await?;
    if let Some(title) = &cmd.title {
        target.title.clone_from(title);
    }
    let relationship = cmd
        .relationship
        .as_deref()
        .unwrap_or(CONFLUENCE_DEFAULT_RELATIONSHIP);
    let global_id = confluence_remote_link_global_id(&target.page_id, cmd.app_id.as_deref());
    let application = confluence_remote_link_application(cmd.application_name.as_deref());

    if cmd.dry_run {
        let path = client.jira_api_path(&format!(
            "issue/{}/remotelink",
            path_segment("issue key", &cmd.key)?
        ));
        let body = remote_issue_link_body(
            &target.url,
            &target.title,
            cmd.summary.as_deref(),
            Some(relationship),
            Some(&global_id),
            Some(&application),
        );
        let rendered =
            serde_json::to_string_pretty(&body).context("Failed to render the request")?;
        safe_writeln!(
            writer,
            "Would link Confluence page {} ({:?}) to {}.\n\nPOST {}\n{}",
            terminal::line(&target.page_id),
            terminal::line(&target.title),
            terminal::line(&cmd.key),
            terminal::line(&path),
            rendered,
        )?;
        return Ok(());
    }

    let link = client
        .link_confluence_page(
            &cmd.key,
            &target,
            cmd.summary.as_deref(),
            cmd.relationship.as_deref(),
            cmd.app_id.as_deref(),
            cmd.application_name.as_deref(),
        )
        .await?;
    if link.updated {
        safe_writeln!(
            writer,
            "Updated Confluence link {} on {} for page {} ({:?}): a link with this global ID \
             already existed, and the update replaced all of its fields.",
            link.id,
            cmd.key,
            target.page_id,
            terminal::line(&target.title),
        )?;
    } else {
        safe_writeln!(
            writer,
            "Linked Confluence page {} ({:?}) to {} (remote link {}).",
            target.page_id,
            terminal::line(&target.title),
            cmd.key,
            link.id,
        )?;
    }
    Ok(())
}

/// Deletes a remote (external URL) link from a JIRA issue.
#[derive(Parser)]
pub struct DeleteRemoteLinkCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Remote link ID to delete (from `link remote list`).
    #[arg(long)]
    pub link_id: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be deleted without deleting it. Reads the remote
    /// link to name it.
    #[arg(long)]
    pub dry_run: bool,
}

impl DeleteRemoteLinkCommand {
    /// Deletes the remote link.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let mut reader = crate::cli::confirm::stdin_reader();
        let mut writer = io::stdout();
        self.execute_with_io(&client, &mut reader, &mut writer)
            .await
    }

    /// Inner form taking explicit client and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        client: &AtlassianClient,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        path_segment("issue key", &self.key)?;
        path_segment("remote link ID", &self.link_id)?;
        // Read the link first, so the prompt and the dry run name it and a
        // missing ID fails here (rust-works/jiraiya#490). `--force` alone
        // skips it, as it skips the prompt.
        let asked = if !self.force || self.dry_run {
            Some(
                client
                    .remote_link_delete_target(&self.key, &self.link_id)
                    .await?,
            )
        } else {
            None
        };
        // Only the question and the dry run show the name.
        let target = asked
            .as_ref()
            .map_or_else(Default::default, |target| target.name.as_str());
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
            GuardOutcome::Proceed => {
                // Nothing is deleted if it was edited while the question waited
                // (rust-works/jiraiya#728).
                if let Some(asked) = &asked {
                    asked.recheck(
                        client
                            .remote_link_delete_target(&self.key, &self.link_id)
                            .await,
                    )?;
                }
                client
                    .delete_remote_issue_link(&self.key, &self.link_id)
                    .await?;
                safe_writeln!(
                    writer,
                    "Deleted remote link {} on {}.",
                    self.link_id,
                    self.key
                )?;
                Ok(())
            }
            GuardOutcome::Cancelled | GuardOutcome::DryRun => Ok(()),
        }
    }
}

/// Fetches and displays issue links.
async fn run_list_links(client: &AtlassianClient, key: &str, output: &OutputFormat) -> Result<()> {
    let links = client.get_issue_links(key).await?;
    print_listing(&links, output, || issue_links_listing(key, &links))
}

/// Fetches and displays link types.
async fn run_link_types(client: &AtlassianClient, output: &OutputFormat) -> Result<()> {
    let types = client.get_link_types().await?;
    print_listing(&types, output, || link_types_listing(&types))
}

/// Creates a link between two issues and reports it, or with `dry_run` shows
/// the request that would create it. With a comment, either warns when
/// customers may see it.
async fn run_create_link(
    client: &AtlassianClient,
    link: &NewLink<'_>,
    dry_run: bool,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let described = format!(
        "{} {} {} (type: {})",
        link.inward,
        format_link_direction(link.link_type),
        link.outward,
        link.link_type
    );
    if dry_run {
        let preview = link.preview(client, Caller::Cli).await?;
        let comment = preview
            .commented
            .map_or_else(String::new, |key| format!(", with a comment on {key}"));
        let body =
            serde_json::to_string_pretty(&preview.body).context("Failed to render the request")?;
        safe_writeln!(
            writer,
            "Would link {}{}.\n\nPOST {}\n{}",
            terminal::line(&described),
            terminal::line(&comment),
            terminal::line(&preview.path),
            terminal::json(&body)
        )?;
        return Ok(());
    }
    link.create(client, Caller::Cli).await?;
    match link.commented() {
        Some(key) => safe_writeln!(
            writer,
            "Linked {described}, and added the comment to {key}."
        )?,
        None => safe_writeln!(writer, "Linked {described}.")?,
    }
    Ok(())
}

/// Sets the parent of an issue, or removes it when `parent` is `None`.
async fn run_parent_link(
    client: &AtlassianClient,
    parent: Option<&str>,
    child: &str,
) -> Result<()> {
    if let Some(parent) = parent {
        if parent.trim().is_empty() {
            bail!("`--parent` is empty; pass `--remove` to remove the parent of {child}");
        }
        client.set_issue_parent(child, parent).await?;
        safe_println!("Set parent of {child} to {parent}.");
    } else {
        client.remove_issue_parent(child).await?;
        safe_println!("Removed the parent of {child}.");
    }
    Ok(())
}

/// Formats a link direction arrow for display.
fn format_link_direction(type_name: &str) -> &str {
    match type_name.to_lowercase().as_str() {
        "relates to" | "relates" => "↔",
        _ => "→",
    }
}

/// An issue's links as a listing.
fn issue_links_listing(key: &str, links: &[JiraIssueLink]) -> Listing {
    let columns = [
        Column::new("ID"),
        Column::new("TYPE"),
        // "outward" is the longest direction.
        Column::new("DIR").min_width(7),
        Column::new("KEY"),
        Column::new("SUMMARY"),
    ];
    let rows = links.iter().map(|link| {
        vec![
            Cell::new(&link.id),
            Cell::new(&link.link_type),
            Cell::new(&link.direction),
            Cell::new(&link.linked_issue_key),
            Cell::new(&link.linked_issue_summary),
        ]
    });
    Listing::new(Table::new(columns).rows(rows)).empty_text(format!("{key}: no links."))
}

/// The link types as a listing.
fn link_types_listing(types: &[JiraLinkType]) -> Listing {
    let rows = types.iter().map(|t| {
        vec![
            Cell::new(&t.id),
            Cell::new(&t.name),
            Cell::new(&t.inward),
            Cell::new(&t.outward),
        ]
    });
    Listing::new(Table::new(["ID", "NAME", "INWARD", "OUTWARD"]).rows(rows))
        .empty_text("No link types found.")
}

/// Fetches and displays remote (external URL) issue links.
async fn run_list_remote_links(
    client: &AtlassianClient,
    key: &str,
    output: &OutputFormat,
) -> Result<()> {
    let links = client.get_remote_issue_links(key).await?;
    print_listing(&links, output, || remote_links_listing(key, &links))
}

/// An issue's remote links as a listing.
fn remote_links_listing(key: &str, links: &[JiraRemoteIssueLink]) -> Listing {
    let rows = links.iter().map(|link| {
        vec![
            Cell::new(&link.id),
            Cell::optional(link.relationship.as_deref()),
            Cell::optional(link.object.title.as_deref()),
            Cell::new(&link.object.url),
        ]
    });
    Listing::new(Table::new(["ID", "RELATIONSHIP", "TITLE", "URL"]).rows(rows))
        .empty_text(format!("{key}: no remote links."))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::client::ISSUE_LINK_COMMENT;
    use crate::atlassian::jira_comment_audience::mount_project_type;
    use crate::atlassian::warnings;
    use crate::test_support::atlassian_env::AtlassianEnvGuard;
    use crate::test_support::failing_io::FailingWriter;

    fn sample_link_type(id: &str, name: &str, inward: &str, outward: &str) -> JiraLinkType {
        JiraLinkType {
            id: id.to_string(),
            name: name.to_string(),
            inward: inward.to_string(),
            outward: outward.to_string(),
        }
    }

    // ── format_link_direction ──────────────────────────────────────

    #[test]
    fn format_direction_blocks() {
        assert_eq!(format_link_direction("Blocks"), "→");
    }

    #[test]
    fn format_direction_relates() {
        assert_eq!(format_link_direction("Relates to"), "↔");
    }

    #[test]
    fn format_direction_unknown() {
        assert_eq!(format_link_direction("Custom Link"), "→");
    }

    #[test]
    fn format_direction_case_insensitive() {
        assert_eq!(format_link_direction("BLOCKS"), "→");
        assert_eq!(format_link_direction("duplicates"), "→");
    }

    // ── print_link_types ───────────────────────────────────────────

    #[test]
    fn link_types_listing_without_types() {
        assert_eq!(
            link_types_listing(&[]).table_view(),
            "No link types found.\n"
        );
    }

    #[test]
    fn link_types_listing_orders_its_columns() {
        let types = vec![
            sample_link_type("1", "Blocks", "is blocked by", "blocks"),
            sample_link_type("2", "Clones", "is cloned by", "clones"),
        ];
        assert_eq!(
            link_types_listing(&types).csv_view(),
            "\"ID\",NAME,INWARD,OUTWARD\r\n1,Blocks,is blocked by,blocks\r\n\
             2,Clones,is cloned by,clones\r\n"
        );
    }

    // ── print_issue_links ───────────────────────────────────────────

    fn sample_link(
        id: &str,
        link_type: &str,
        direction: &str,
        key: &str,
        summary: &str,
    ) -> JiraIssueLink {
        JiraIssueLink {
            id: id.to_string(),
            link_type: link_type.to_string(),
            direction: direction.to_string(),
            linked_issue_key: key.to_string(),
            linked_issue_summary: summary.to_string(),
        }
    }

    #[test]
    fn issue_links_listing_without_links() {
        assert_eq!(
            issue_links_listing("PROJ-1", &[]).table_view(),
            "PROJ-1: no links.\n"
        );
    }

    #[test]
    fn issue_links_listing_orders_its_columns() {
        let links = vec![
            sample_link("100", "Blocks", "outward", "PROJ-2", "Blocked issue"),
            sample_link("101", "Relates", "inward", "PROJ-3", "Related issue"),
        ];
        let listing = issue_links_listing("PROJ-1", &links);
        assert_eq!(
            listing.csv_view(),
            "\"ID\",TYPE,DIR,KEY,SUMMARY\r\n100,Blocks,outward,PROJ-2,Blocked issue\r\n\
             101,Relates,inward,PROJ-3,Related issue\r\n"
        );
        assert!(listing
            .table_view()
            .starts_with("ID   TYPE     DIR      KEY     SUMMARY\n"));
    }

    // ── dispatch ───────────────────────────────────────────────────

    #[test]
    fn link_command_list_variant() {
        let cmd = LinkCommand {
            command: LinkSubcommands::List(ListLinksCommand {
                key: "PROJ-1".to_string(),
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, LinkSubcommands::List(_)));
    }

    #[test]
    fn link_command_types_variant() {
        let cmd = LinkCommand {
            command: LinkSubcommands::Types(TypesCommand {
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, LinkSubcommands::Types(_)));
    }

    #[test]
    fn link_command_create_variant() {
        let cmd = LinkCommand {
            command: LinkSubcommands::Create(CreateLinkCommand {
                r#type: "Blocks".to_string(),
                inward: "PROJ-1".to_string(),
                outward: "PROJ-2".to_string(),
                comment: None,
                dry_run: false,
            }),
        };
        assert!(matches!(cmd.command, LinkSubcommands::Create(_)));
    }

    #[test]
    fn link_command_remove_variant() {
        let cmd = LinkCommand {
            command: LinkSubcommands::Remove(RemoveLinkCommand {
                link_id: "12345".to_string(),
                force: true,
                dry_run: false,
            }),
        };
        assert!(matches!(cmd.command, LinkSubcommands::Remove(_)));
    }

    #[test]
    fn remove_link_command_dry_run_field_default_false() {
        let cmd = RemoveLinkCommand {
            link_id: "12345".to_string(),
            force: false,
            dry_run: false,
        };
        assert!(!cmd.force);
        assert!(!cmd.dry_run);
    }

    #[test]
    fn link_command_parent_variant() {
        let cmd = LinkCommand {
            command: LinkSubcommands::Parent(ParentLinkCommand {
                parent: Some("EPIC-1".to_string()),
                child: "PROJ-2".to_string(),
                remove: false,
            }),
        };
        assert!(matches!(cmd.command, LinkSubcommands::Parent(_)));
    }

    // ── struct fields ──────────────────────────────────────────────

    #[test]
    fn create_link_command_fields() {
        let cmd = CreateLinkCommand {
            r#type: "Blocks".to_string(),
            inward: "PROJ-1".to_string(),
            outward: "PROJ-2".to_string(),
            comment: None,
            dry_run: false,
        };
        assert_eq!(cmd.r#type, "Blocks");
        assert_eq!(cmd.inward, "PROJ-1");
        assert_eq!(cmd.outward, "PROJ-2");
    }

    #[test]
    fn parent_link_command_fields() {
        let cmd = ParentLinkCommand {
            parent: Some("EPIC-1".to_string()),
            child: "STORY-1".to_string(),
            remove: false,
        };
        assert_eq!(cmd.parent.as_deref(), Some("EPIC-1"));
        assert_eq!(cmd.child, "STORY-1");
    }

    /// Parses `jira link parent` arguments the way the CLI does.
    fn parse_parent(args: &[&str]) -> Result<ParentLinkCommand, clap::Error> {
        ParentLinkCommand::try_parse_from(std::iter::once("parent").chain(args.iter().copied()))
    }

    #[test]
    fn parent_link_takes_a_parent_or_remove_but_not_both() {
        // Issue #215: `--remove` takes the place of `--parent`.
        let set = parse_parent(&["--epic", "EPIC-1", "--issue", "PROJ-2"]).unwrap();
        assert_eq!(set.parent.as_deref(), Some("EPIC-1"));
        assert!(!set.remove);
        let removed = parse_parent(&["--remove", "--child", "PROJ-2"]).unwrap();
        assert_eq!(removed.parent, None);
        assert!(removed.remove);
        assert_eq!(removed.child, "PROJ-2");

        let error_kind = |args: &[&str]| parse_parent(args).map(|_| ()).unwrap_err().kind();
        assert_eq!(
            error_kind(&["--child", "PROJ-2"]),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        assert_eq!(
            error_kind(&["--parent", "EPIC-1", "--remove", "--child", "PROJ-2"]),
            clap::error::ErrorKind::ArgumentConflict
        );
    }

    // ── run_* link functions ───────────────────────────────────────

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    #[tokio::test]
    async fn run_list_links_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "key": "PROJ-1",
                    "fields": {
                        "summary": "Issue",
                        "issuelinks": []
                    }
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(run_list_links(&client, "PROJ-1", &OutputFormat::Table)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn run_list_links_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/NOPE-1"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_list_links(&client, "NOPE-1", &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn run_link_types_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issueLinkType"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issueLinkTypes": [
                        {"id": "1", "name": "Blocks", "inward": "is blocked by", "outward": "blocks"}
                    ]
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(run_link_types(&client, &OutputFormat::Table).await.is_ok());
    }

    #[tokio::test]
    async fn run_link_types_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issueLinkType"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_link_types(&client, &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn run_create_link_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issueLink"))
            .respond_with(wiremock::ResponseTemplate::new(201))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let (result, warned) = run_link(&client, "Blocks", None, false).await;
        assert_eq!(result.unwrap(), "Linked PROJ-1 → PROJ-2 (type: Blocks).\n");
        assert!(warned.is_empty(), "{warned:?}");
        // Nothing is read for a link without a comment.
        assert_eq!(requests(&server).await, ["POST /rest/api/3/issueLink"]);
    }

    #[tokio::test]
    async fn run_create_link_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issueLink"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Bad"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let error = run_link(&client, "Bad", None, false).await.0.unwrap_err();
        assert!(error.to_string().contains("400"));
        assert!(!format!("{error:#}").contains("comment"), "{error:#}");
    }

    /// Runs `link create` of PROJ-1 and PROJ-2, and returns what it printed
    /// with the warnings it reported.
    async fn run_link(
        client: &AtlassianClient,
        link_type: &str,
        comment: Option<&str>,
        dry_run: bool,
    ) -> (Result<String>, Vec<String>) {
        warnings::collect(async {
            let link = NewLink::new(link_type, "PROJ-1", "PROJ-2", comment, Caller::Cli)?;
            let mut out = Vec::new();
            run_create_link(client, &link, dry_run, &mut out).await?;
            Ok(String::from_utf8(out).unwrap())
        })
        .await
    }

    async fn requests(server: &wiremock::MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect()
    }

    /// The body of a `Blocks` link of PROJ-1 and PROJ-2 with the comment
    /// `note`.
    fn commented_body() -> serde_json::Value {
        serde_json::json!({
            "type": {"name": "Blocks"},
            "inwardIssue": {"key": "PROJ-1"},
            "outwardIssue": {"key": "PROJ-2"},
            "comment": {"body": {"version": 1, "type": "doc", "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "note"}]}
            ]}}
        })
    }

    async fn mount_commented_link(server: &wiremock::MockServer, status: u16, expected: u64) {
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issueLink"))
            .and(wiremock::matchers::body_json(commented_body()))
            .respond_with(wiremock::ResponseTemplate::new(status))
            .expect(expected)
            .mount(server)
            .await;
    }

    async fn mount_project_types(server: &wiremock::MockServer, inward: &str, outward: &str) {
        mount_project_type(server, "PROJ-1", inward).await;
        mount_project_type(server, "PROJ-2", outward).await;
    }

    const READS: [&str; 2] = [
        "GET /rest/api/3/issue/PROJ-1",
        "GET /rest/api/3/issue/PROJ-2",
    ];
    const POST: &str = "POST /rest/api/3/issueLink";

    #[tokio::test]
    async fn a_comment_is_sent_with_the_link() {
        let server = wiremock::MockServer::start().await;
        mount_project_types(&server, "software", "business").await;
        mount_commented_link(&server, 201, 1).await;
        let client = mock_client(&server.uri());
        let (result, warned) = run_link(&client, "Blocks", Some("note"), false).await;
        assert_eq!(
            result.unwrap(),
            "Linked PROJ-1 → PROJ-2 (type: Blocks), and added the comment to PROJ-1.\n"
        );
        assert!(warned.is_empty(), "{warned:?}");
        assert_eq!(requests(&server).await, [READS[0], READS[1], POST]);
    }

    /// The warnings of a commented link between issues in projects of the
    /// types `inward` and `outward`, made or only previewed.
    async fn link_warnings(inward: &str, outward: &str, dry_run: bool) -> Vec<String> {
        let server = wiremock::MockServer::start().await;
        mount_project_types(&server, inward, outward).await;
        mount_commented_link(&server, 201, u64::from(!dry_run)).await;
        let client = mock_client(&server.uri());
        let (result, warned) = run_link(&client, "Blocks", Some("note"), dry_run).await;
        result.unwrap();
        warned
    }

    /// How a warning of the outward issue begins.
    const OUTWARD: &str = "Jira has been seen to add a link's comment to the inward issue \
                           (PROJ-1), but Atlassian describes it as added to the outward one, so \
                           check where it lands. PROJ-2 is in a ";

    #[tokio::test]
    async fn a_link_comment_on_a_service_project_is_warned_of() {
        for (kind, says) in [
            ("service_desk", "customers who can see the request"),
            ("customer_service", "does not know whether"),
        ] {
            for dry_run in [false, true] {
                let warned = link_warnings(kind, "software", dry_run).await;
                let [warning] = warned.as_slice() else {
                    panic!("{warned:?}")
                };
                assert!(warning.starts_with("PROJ-1 is in a"), "{warning}");
                assert!(warning.contains(says), "{warning}");
                assert!(
                    warning.ends_with(
                        "create the link without `--comment` and add the note with `jira \
                         comment add --internal`"
                    ),
                    "{warning}"
                );
            }
        }
    }

    /// Atlassian's description names the outward issue as the commented one.
    #[tokio::test]
    async fn a_service_project_on_the_outward_side_is_warned_of_too() {
        let warned = link_warnings("software", "service_desk", false).await;
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(
            warned[0].starts_with(&format!("{OUTWARD}Jira Service Management project")),
            "{warned:?}"
        );
    }

    /// An inward type that is only unrecognised does not hide the customers
    /// of the outward issue; customers on the inward one need no more said.
    #[tokio::test]
    async fn only_customers_on_the_inward_side_end_the_warnings() {
        let warned = link_warnings("customer_service", "service_desk", false).await;
        assert_eq!(warned.len(), 2, "{warned:?}");
        assert!(
            warned[0].starts_with("PROJ-1 is in a project"),
            "{warned:?}"
        );
        assert!(
            warned[1].starts_with(&format!("{OUTWARD}Jira Service Management project")),
            "{warned:?}"
        );
        let warned = link_warnings("service_desk", "service_desk", false).await;
        assert_eq!(warned.len(), 1, "{warned:?}");
    }

    #[tokio::test]
    async fn a_commented_link_is_not_sent_when_a_project_cannot_be_read() {
        for (unread, dry_run) in [("PROJ-1", false), ("PROJ-2", false), ("PROJ-2", true)] {
            let server = wiremock::MockServer::start().await;
            let read = if unread == "PROJ-1" {
                "PROJ-2"
            } else {
                "PROJ-1"
            };
            mount_project_type(&server, read, "software").await;
            let client = mock_client(&server.uri());
            let error = run_link(&client, "Blocks", Some("note"), dry_run)
                .await
                .0
                .unwrap_err();
            let text = format!("{error:#}");
            assert!(
                text.starts_with("the link was not created and the comment was not added: "),
                "{text}"
            );
            assert!(
                text.contains(&format!("could not tell whether {unread}")),
                "{text}"
            );
            let requests = requests(&server).await;
            assert!(!requests.iter().any(|r| r == POST), "{requests:?}");
        }
    }

    #[tokio::test]
    async fn a_dry_run_shows_the_link_and_sends_nothing() {
        let server = wiremock::MockServer::start().await;
        let client = mock_client(&server.uri());
        let printed = run_link(&client, "Blocks", None, true).await.0.unwrap();
        assert!(
            printed.starts_with(
                "Would link PROJ-1 → PROJ-2 (type: Blocks).\n\nPOST /rest/api/3/issueLink\n"
            ),
            "{printed}"
        );
        assert!(!printed.contains("comment"), "{printed}");
        assert!(requests(&server).await.is_empty());

        mount_project_types(&server, "software", "software").await;
        let printed = run_link(&client, "Blocks", Some("note"), true)
            .await
            .0
            .unwrap();
        let (head, body) = printed.split_once("/rest/api/3/issueLink\n").unwrap();
        assert_eq!(
            head,
            "Would link PROJ-1 → PROJ-2 (type: Blocks), with a comment on PROJ-1.\n\nPOST "
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(body).unwrap(),
            commented_body()
        );
        assert_eq!(requests(&server).await, READS);
    }

    /// Jira was seen to create the link when it refused the comment with 400.
    #[tokio::test]
    async fn a_refused_comment_says_the_link_may_exist() {
        for (status, may_exist) in [(400, true), (404, false), (413, false), (501, false)] {
            let server = wiremock::MockServer::start().await;
            mount_project_types(&server, "software", "software").await;
            mount_commented_link(&server, status, 1).await;
            let client = mock_client(&server.uri());
            let error = run_link(&client, "Blocks", Some("note"), false)
                .await
                .0
                .unwrap_err();
            let text = format!("{error:#}");
            assert_eq!(
                text.starts_with(
                    "the comment was not added, but Jira may have created the link all the \
                     same: check with `jira link list PROJ-1` (MCP: `jira_link_list`)."
                ),
                may_exist,
                "{status}: {text}"
            );
            assert!(!text.contains("may have been added"), "{status}: {text}");
        }
    }

    #[test]
    fn an_empty_comment_is_none_and_a_blank_one_is_refused() {
        let link = NewLink::new("Blocks", "PROJ-1", "PROJ-2", Some(""), Caller::Cli).unwrap();
        assert_eq!(link.commented(), None);
        for (caller, names) in [(Caller::Cli, "`--comment`"), (Caller::Mcp, "`comment`")] {
            let error =
                NewLink::new("Blocks", "PROJ-1", "PROJ-2", Some("  \n "), caller).unwrap_err();
            assert!(error.to_string().contains(names), "{error}");
            assert!(error.to_string().contains("is blank"), "{error}");
        }
    }

    #[tokio::test]
    async fn server_and_data_center_take_no_link_comment() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        for dry_run in [false, true] {
            let error = run_link(&client, "Blocks", Some("note"), dry_run)
                .await
                .0
                .unwrap_err();
            let text = format!("{error:#}");
            assert!(text.contains(ISSUE_LINK_COMMENT), "{text}");
        }
        assert!(requests(&server).await.is_empty());
        // A link without one is made as before.
        run_link(&client, "Blocks", None, true).await.0.unwrap();
    }

    #[tokio::test]
    async fn a_link_report_that_cannot_be_written_is_an_error() {
        for dry_run in [true, false] {
            let server = wiremock::MockServer::start().await;
            mount_project_types(&server, "software", "software").await;
            mount_commented_link(&server, 201, u64::from(!dry_run)).await;
            let client = mock_client(&server.uri());
            let link =
                NewLink::new("Blocks", "PROJ-1", "PROJ-2", Some("note"), Caller::Cli).unwrap();
            let error = run_create_link(&client, &link, dry_run, &mut FailingWriter)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("simulated"), "{error:#}");
        }
    }

    #[test]
    fn a_comment_that_is_not_valid_adf_is_refused() {
        let nested = ":::panel{type=info}\n:::expand{title=t}\nx\n:::\n:::";
        assert!(body_to_validated_adf(nested).is_err());
        assert!(NewLink::new("Blocks", "PROJ-1", "PROJ-2", Some(nested), Caller::Cli).is_err());
    }

    #[tokio::test]
    async fn create_link_command_sends_the_comment_to_the_configured_site() {
        let server = wiremock::MockServer::start().await;
        mount_project_types(&server, "software", "software").await;
        mount_commented_link(&server, 201, 1).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let cmd = CreateLinkCommand::try_parse_from([
            "create",
            "--type",
            "Blocks",
            "--inward",
            "PROJ-1",
            "--outward",
            "PROJ-2",
            "--comment",
            "note",
        ])
        .unwrap();
        cmd.execute().await.unwrap();
    }

    #[tokio::test]
    async fn create_link_command_refuses_a_blank_comment_before_any_credentials() {
        let cmd = CreateLinkCommand::try_parse_from([
            "create",
            "--type",
            "Blocks",
            "--inward",
            "PROJ-1",
            "--outward",
            "PROJ-2",
            "--comment",
            "  ",
        ])
        .unwrap();
        let error = cmd.execute().await.unwrap_err();
        assert!(error.to_string().contains("is blank"), "{error}");
    }

    #[tokio::test]
    async fn remove_link_execute_force_calls_api() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/3/issueLink/12345"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = RemoveLinkCommand {
            link_id: "12345".to_string(),
            force: true,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Removed link 12345."));
    }

    /// Answers the read of link 12345 (PROJ-1 blocks PROJ-2) that a
    /// removal's prompt and dry run make (rust-works/jiraiya#490).
    async fn mount_issue_link(server: &wiremock::MockServer) {
        crate::test_support::mount_delete_target(
            server,
            "/rest/api/3/issueLink/12345",
            serde_json::json!({
                "id": "12345",
                "type": {"name": "Blocks", "inward": "is blocked by", "outward": "blocks"},
                "inwardIssue": {"key": "PROJ-1"},
                "outwardIssue": {"key": "PROJ-2"}
            }),
        )
        .await;
    }

    /// Answers the read of remote link 10010 on PROJ-1 that a delete's prompt
    /// and dry run make (rust-works/jiraiya#490).
    async fn mount_remote_link(server: &wiremock::MockServer) {
        crate::test_support::mount_delete_target(
            server,
            "/rest/api/3/issue/PROJ-1/remotelink/10010",
            serde_json::json!({
                "id": 10010,
                "object": {"url": "https://example.com/doc", "title": "Design doc"}
            }),
        )
        .await;
    }

    /// rust-works/jiraiya#490: a dry run of a link, or a remote link, that
    /// does not exist fails, rather than saying it would remove it.
    #[tokio::test]
    async fn dry_runs_of_missing_links_fail() {
        let server = wiremock::MockServer::start().await;
        let client = mock_client(&server.uri());
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        let err = RemoveLinkCommand {
            link_id: "99999".to_string(),
            force: false,
            dry_run: true,
        }
        .execute_with_io(&client, &mut input, &mut output)
        .await
        .unwrap_err();
        assert!(
            err.to_string().starts_with("Link 99999 does not exist"),
            "{err}"
        );
        let err = DeleteRemoteLinkCommand {
            key: "PROJ-1".to_string(),
            link_id: "99999".to_string(),
            force: false,
            dry_run: true,
        }
        .execute_with_io(&client, &mut input, &mut output)
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Remote link 99999 on PROJ-1 does not exist"),
            "{err}"
        );
        assert!(output.is_empty());
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn remove_link_execute_dry_run_skips_api() {
        let server = wiremock::MockServer::start().await;
        mount_issue_link(&server).await;

        let client = mock_client(&server.uri());
        let cmd = RemoveLinkCommand {
            link_id: "12345".to_string(),
            force: false,
            dry_run: true,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert_eq!(out, "Would remove link 12345 (PROJ-1 blocks PROJ-2).\n");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn remove_link_execute_prompt_yes_calls_api() {
        let server = wiremock::MockServer::start().await;
        mount_issue_link(&server).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/3/issueLink/12345"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = RemoveLinkCommand {
            link_id: "12345".to_string(),
            force: false,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Remove link 12345 (PROJ-1 blocks PROJ-2)? [y/N] "));
        assert!(out.contains("Removed link 12345."));
    }

    #[tokio::test]
    async fn remove_link_execute_prompt_no_skips_api() {
        let server = wiremock::MockServer::start().await;
        mount_issue_link(&server).await;

        let client = mock_client(&server.uri());
        let cmd = RemoveLinkCommand {
            link_id: "12345".to_string(),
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
        assert!(!out.contains("Removed link"));
    }

    #[tokio::test]
    async fn remove_link_execute_api_error_propagates() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/3/issueLink/99999"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = RemoveLinkCommand {
            link_id: "99999".to_string(),
            force: true,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        let err = cmd
            .execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn run_parent_link_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-2"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(run_parent_link(&client, Some("EPIC-1"), "PROJ-2")
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn run_parent_link_removes_the_parent() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-2"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {"parent": null}
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        run_parent_link(&client, None, "PROJ-2").await.unwrap();
    }

    #[tokio::test]
    async fn run_parent_link_remove_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-3"))
            .respond_with(
                wiremock::ResponseTemplate::new(400)
                    .set_body_string("You can not remove a subtask's parent"),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_parent_link(&client, None, "PROJ-3").await.unwrap_err();
        assert!(err.to_string().contains("400"), "{err}");
    }

    #[tokio::test]
    async fn run_parent_link_refuses_an_empty_parent() {
        // Nothing listens here: the empty key is refused before any request.
        let client = mock_client("http://127.0.0.1:1");
        let err = run_parent_link(&client, Some(" "), "PROJ-2")
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "`--parent` is empty; pass `--remove` to remove the parent of PROJ-2"
        );
    }

    #[tokio::test]
    async fn run_parent_link_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-2"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_parent_link(&client, Some("EPIC-1"), "PROJ-2")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    /// End-to-end exercise of the public `execute()` chain for the `parent`
    /// subcommand: `LinkCommand::execute` → `ParentLinkCommand::execute` →
    /// `create_client` → API. Covers the dispatch arm and the wrapper the
    /// `run_parent_link` unit tests skip.
    #[tokio::test]
    async fn link_command_parent_execute_drives_create_client_and_calls_api() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-2"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let cmd = LinkCommand {
            command: LinkSubcommands::Parent(ParentLinkCommand {
                parent: Some("EPIC-1".to_string()),
                child: "PROJ-2".to_string(),
                remove: false,
            }),
        };
        cmd.execute().await.unwrap();
    }

    /// Force-mode + failing writer covers `?` on the post-API writeln.
    #[tokio::test]
    async fn remove_link_execute_force_propagates_writeln_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/3/issueLink/12345"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = RemoveLinkCommand {
            link_id: "12345".to_string(),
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

    /// Dry-run with a failing writer covers `?` on guard_destructive_with_io.
    #[tokio::test]
    async fn remove_link_execute_dry_run_propagates_guard_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = wiremock::MockServer::start().await;
        mount_issue_link(&server).await;
        let client = mock_client(&server.uri());
        let cmd = RemoveLinkCommand {
            link_id: "12345".to_string(),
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

    /// End-to-end exercise of the public `RemoveLinkCommand::execute()`
    /// wrapper.
    #[tokio::test]
    async fn remove_link_execute_drives_create_client_and_calls_api() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/rest/api/3/issueLink/12345"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let cmd = RemoveLinkCommand {
            link_id: "12345".to_string(),
            force: true,
            dry_run: false,
        };
        cmd.execute().await.unwrap();
    }

    // ── remote links ───────────────────────────────────────────────

    use crate::atlassian::jira_types::{JiraRemoteIssueLinkIcon, JiraRemoteIssueLinkObject};

    fn sample_remote_link(
        id: &str,
        relationship: Option<&str>,
        url: &str,
        title: Option<&str>,
        icon_title: Option<&str>,
    ) -> JiraRemoteIssueLink {
        JiraRemoteIssueLink {
            id: id.to_string(),
            global_id: None,
            application: None,
            relationship: relationship.map(String::from),
            object: JiraRemoteIssueLinkObject {
                url: url.to_string(),
                title: title.map(String::from),
                summary: None,
                icon: icon_title.map(|t| JiraRemoteIssueLinkIcon {
                    url: None,
                    title: Some(t.to_string()),
                }),
            },
        }
    }

    #[test]
    fn remote_links_listing_without_links() {
        assert_eq!(
            remote_links_listing("PROJ-1", &[]).table_view(),
            "PROJ-1: no remote links.\n"
        );
    }

    #[test]
    fn remote_links_listing_orders_its_columns() {
        let links = vec![
            sample_remote_link(
                "10001",
                Some("mentioned in"),
                "https://example.atlassian.net/wiki/page/1",
                Some("Design doc"),
                Some("Confluence Page"),
            ),
            sample_remote_link(
                "10002",
                None,
                "https://bitbucket.org/acme/repo/pull-requests/42",
                None,
                None,
            ),
        ];
        assert_eq!(
            remote_links_listing("PROJ-1", &links).csv_view(),
            "\"ID\",RELATIONSHIP,TITLE,URL\r\n\
             10001,mentioned in,Design doc,https://example.atlassian.net/wiki/page/1\r\n\
             10002,,,https://bitbucket.org/acme/repo/pull-requests/42\r\n"
        );
    }

    #[test]
    fn link_command_remote_variant() {
        let cmd = LinkCommand {
            command: LinkSubcommands::Remote(RemoteLinkCommand {
                command: RemoteLinkSubcommands::List(ListRemoteLinksCommand {
                    key: "PROJ-1".to_string(),
                    output: OutputFormat::Table,
                }),
            }),
        };
        assert!(matches!(cmd.command, LinkSubcommands::Remote(_)));
    }

    #[tokio::test]
    async fn run_list_remote_links_table_ok() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {
                        "id": 10001,
                        "relationship": "mentioned in",
                        "object": {
                            "url": "https://example.atlassian.net/wiki/page/1",
                            "title": "Design doc"
                        }
                    }
                ])),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(
            run_list_remote_links(&client, "PROJ-1", &OutputFormat::Table)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_list_remote_links_yaml_ok() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(
            run_list_remote_links(&client, "PROJ-1", &OutputFormat::Yaml)
                .await
                .is_ok()
        );
    }

    /// End-to-end exercise of the nested public `execute()` chain for the
    /// remote-link `list` subcommand: outer `LinkCommand::execute` →
    /// `RemoteLinkCommand::execute` → `ListRemoteLinksCommand::execute` →
    /// `create_client` → API.
    #[tokio::test]
    async fn link_command_remote_list_execute_drives_create_client_and_calls_api() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let cmd = LinkCommand {
            command: LinkSubcommands::Remote(RemoteLinkCommand {
                command: RemoteLinkSubcommands::List(ListRemoteLinksCommand {
                    key: "PROJ-1".to_string(),
                    output: OutputFormat::Yaml,
                }),
            }),
        };
        cmd.execute().await.unwrap();
    }

    #[test]
    fn link_command_remote_create_variant() {
        let cmd = LinkCommand {
            command: LinkSubcommands::Remote(RemoteLinkCommand {
                command: RemoteLinkSubcommands::Create(CreateRemoteLinkCommand {
                    key: "PROJ-1".to_string(),
                    url: "https://x".to_string(),
                    title: "T".to_string(),
                    summary: None,
                    relationship: None,
                    global_id: None,
                    application_type: None,
                    application_name: None,
                }),
            }),
        };
        assert!(matches!(cmd.command, LinkSubcommands::Remote(_)));
    }

    #[tokio::test]
    async fn remote_create_execute_drives_create_client_and_posts() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": 10010})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let cmd = CreateRemoteLinkCommand {
            key: "PROJ-1".to_string(),
            url: "https://example.com/doc".to_string(),
            title: "Design doc".to_string(),
            summary: Some("Architecture".to_string()),
            relationship: Some("relates to".to_string()),
            global_id: None,
            application_type: None,
            application_name: None,
        };
        cmd.execute().await.unwrap();
    }

    fn remote_create_cmd(global_id: Option<&str>) -> CreateRemoteLinkCommand {
        CreateRemoteLinkCommand {
            key: "PROJ-1".to_string(),
            url: "https://example.com/doc".to_string(),
            title: "Design doc".to_string(),
            summary: None,
            relationship: None,
            global_id: global_id.map(str::to_string),
            application_type: None,
            application_name: None,
        }
    }

    /// Runs `run_create_remote_link` against a server answering `status`, and
    /// returns what it printed.
    async fn remote_create_output(status: u16) -> String {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({"globalId": "sys=example/doc"}),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(status)
                    .set_body_json(serde_json::json!({"id": 10010})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let mut out = Vec::new();
        run_create_remote_link(
            &client,
            &remote_create_cmd(Some("sys=example/doc")),
            &mut out,
        )
        .await
        .unwrap();
        String::from_utf8(out).unwrap()
    }

    /// Jira answers `201 Created` for a new link.
    #[tokio::test]
    async fn remote_create_reports_a_new_link() {
        assert_eq!(
            remote_create_output(201).await,
            "Added remote link 10010 to PROJ-1.\n"
        );
    }

    /// Jira answers `200 OK` when the global ID named an existing link, which it
    /// then replaced: that is not reported as an added link.
    #[tokio::test]
    async fn remote_create_reports_an_updated_link() {
        let out = remote_create_output(200).await;
        assert!(
            out.starts_with("Updated remote link 10010 on PROJ-1:"),
            "{out}"
        );
        assert!(out.contains("replaced all of its fields"), "{out}");
        assert!(!out.contains("Added"), "{out}");
    }

    #[tokio::test]
    async fn remote_create_propagates_a_failed_write() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let mut out = Vec::new();
        let err = run_create_remote_link(&client, &remote_create_cmd(None), &mut out)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");
        assert!(out.is_empty());
    }

    #[tokio::test]
    async fn remote_create_propagates_a_failed_print() {
        use crate::test_support::failing_io::FailingWriter;
        for status in [200, 201] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(
                    wiremock::ResponseTemplate::new(status)
                        .set_body_json(serde_json::json!({"id": 10010})),
                )
                .mount(&server)
                .await;
            let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
            let err = run_create_remote_link(&client, &remote_create_cmd(None), &mut FailingWriter)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("simulated write failure"));
        }
    }

    #[tokio::test]
    async fn remote_delete_force_calls_delete() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink/10010",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = DeleteRemoteLinkCommand {
            key: "PROJ-1".to_string(),
            link_id: "10010".to_string(),
            force: true,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        assert!(String::from_utf8(output)
            .unwrap()
            .contains("Deleted remote link 10010 on PROJ-1."));
    }

    /// Dry-run with a failing writer covers the `?` on the guard call in
    /// `DeleteRemoteLinkCommand::execute_with_io`.
    #[tokio::test]
    async fn remote_delete_dry_run_propagates_guard_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = wiremock::MockServer::start().await;
        mount_remote_link(&server).await;
        let client = mock_client(&server.uri());
        let cmd = DeleteRemoteLinkCommand {
            key: "PROJ-1".to_string(),
            link_id: "10010".to_string(),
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
    async fn remote_delete_force_propagates_writeln_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink/10010",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = DeleteRemoteLinkCommand {
            key: "PROJ-1".to_string(),
            link_id: "10010".to_string(),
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
    async fn remote_delete_dry_run_makes_no_api_call() {
        let server = wiremock::MockServer::start().await;
        mount_remote_link(&server).await;
        let client = mock_client(&server.uri());
        let cmd = DeleteRemoteLinkCommand {
            key: "PROJ-1".to_string(),
            link_id: "10010".to_string(),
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
            "Would delete remote link 10010 on PROJ-1 (Design doc).\n"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn run_list_remote_links_propagates_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/NOPE-1/remotelink",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_list_remote_links(&client, "NOPE-1", &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    /// Drives the nested `Remote` → `Create` dispatch arms through the public
    /// `LinkCommand::execute` chain.
    #[tokio::test]
    async fn link_command_execute_remote_create_arm() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": 10010})),
            )
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        LinkCommand {
            command: LinkSubcommands::Remote(RemoteLinkCommand {
                command: RemoteLinkSubcommands::Create(CreateRemoteLinkCommand {
                    key: "PROJ-1".to_string(),
                    url: "https://example.com/doc".to_string(),
                    title: "Doc".to_string(),
                    summary: None,
                    relationship: None,
                    global_id: None,
                    application_type: None,
                    application_name: None,
                }),
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    /// Drives the nested `Remote` → `Delete` dispatch arms and
    /// `DeleteRemoteLinkCommand::execute`'s create_client + stdio wiring.
    #[tokio::test]
    async fn link_command_execute_remote_delete_arm() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink/10010",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        LinkCommand {
            command: LinkSubcommands::Remote(RemoteLinkCommand {
                command: RemoteLinkSubcommands::Delete(DeleteRemoteLinkCommand {
                    key: "PROJ-1".to_string(),
                    link_id: "10010".to_string(),
                    force: true,
                    dry_run: false,
                }),
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    /// rust-works/jiraiya#728: nothing is deleted when the remote link changed while
    /// the question waited.
    #[tokio::test]
    async fn a_remote_link_changed_while_asked_is_not_deleted() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_changed_target(
            &server,
            "/rest/api/3/issue/PROJ-1/remotelink/10010",
            serde_json::json!({"id": 10010, "object": {"url": "https://example.com/a"}}),
            serde_json::json!({"id": 10010, "object": {"url": "https://example.com/b"}}),
        )
        .await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let cmd = DeleteRemoteLinkCommand {
            key: "PROJ-1".to_string(),
            link_id: "10010".to_string(),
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
            err.starts_with("Remote link 10010 on PROJ-1 was not deleted: its URL changed"),
            "{err}"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn remote_create_sends_application_flags() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "application": {
                    "type": "com.atlassian.confluence",
                    "name": "System Confluence"
                }
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": 10050})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let mut cmd = remote_create_cmd(None);
        cmd.application_type = Some("com.atlassian.confluence".to_string());
        cmd.application_name = Some("System Confluence".to_string());
        let mut out = Vec::new();
        run_create_remote_link(&client, &cmd, &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Added remote link 10050 to PROJ-1.\n"
        );
    }

    fn sample_link_confluence_cmd(dry_run: bool) -> LinkConfluenceCommand {
        LinkConfluenceCommand {
            key: "PROJ-1".to_string(),
            page: "12345".to_string(),
            title: None,
            summary: None,
            relationship: None,
            app_id: None,
            application_name: None,
            dry_run,
        }
    }

    async fn mount_confluence_page_12345(server: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": "Design Spec",
                    "_links": { "webui": "/spaces/ENG/pages/12345/Design+Spec" }
                })),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn link_confluence_creates_and_reports_link() {
        let server = wiremock::MockServer::start().await;
        mount_confluence_page_12345(&server).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "globalId": "pageId=12345",
                "relationship": "Wiki Page",
                "application": {
                    "type": "com.atlassian.confluence",
                    "name": "System Confluence"
                },
                "object": {
                    "url": format!("{}/wiki/spaces/ENG/pages/12345/Design+Spec", server.uri()),
                    "title": "Design Spec"
                }
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": 20010})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let mut out = Vec::new();
        run_link_confluence(&client, &sample_link_confluence_cmd(false), &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Linked Confluence page 12345 (\"Design Spec\") to PROJ-1 (remote link 20010).\n"
        );
    }

    #[tokio::test]
    async fn link_confluence_reports_update_and_applies_overrides() {
        let server = wiremock::MockServer::start().await;
        mount_confluence_page_12345(&server).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "globalId": "appId=app-uuid&pageId=12345",
                "relationship": "mentioned in",
                "application": {
                    "type": "com.atlassian.confluence",
                    "name": "My Wiki"
                },
                "object": {
                    "title": "Custom Title",
                    "summary": "Short note"
                }
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": 20010})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let mut cmd = sample_link_confluence_cmd(false);
        cmd.title = Some("Custom Title".to_string());
        cmd.summary = Some("Short note".to_string());
        cmd.relationship = Some("mentioned in".to_string());
        cmd.app_id = Some("app-uuid".to_string());
        cmd.application_name = Some("My Wiki".to_string());
        let mut out = Vec::new();
        run_link_confluence(&client, &cmd, &mut out).await.unwrap();
        let rendered = String::from_utf8(out).unwrap();
        assert!(
            rendered.starts_with(
                "Updated Confluence link 20010 on PROJ-1 for page 12345 (\"Custom Title\"):"
            ),
            "{rendered}"
        );
    }

    #[tokio::test]
    async fn link_confluence_dry_run_reads_page_and_skips_post() {
        let server = wiremock::MockServer::start().await;
        mount_confluence_page_12345(&server).await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let mut out = Vec::new();
        run_link_confluence(&client, &sample_link_confluence_cmd(true), &mut out)
            .await
            .unwrap();
        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("Would link Confluence page 12345 (\"Design Spec\") to PROJ-1."));
        assert!(rendered.contains("POST /rest/api/3/issue/PROJ-1/remotelink"));
        assert!(rendered.contains("\"com.atlassian.confluence\""));
        assert!(rendered.contains("\"pageId=12345\""));
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn link_confluence_propagates_confluence_and_writer_errors() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let mut out = Vec::new();
        let err = run_link_confluence(&client, &sample_link_confluence_cmd(false), &mut out)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");

        mount_confluence_page_12345(&server).await;
        let err = run_link_confluence(
            &client,
            &sample_link_confluence_cmd(true),
            &mut FailingWriter,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    #[tokio::test]
    async fn link_command_execute_confluence_arm() {
        let server = wiremock::MockServer::start().await;
        mount_confluence_page_12345(&server).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/remotelink",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": 20020})),
            )
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        LinkCommand {
            command: LinkSubcommands::Confluence(sample_link_confluence_cmd(false)),
        }
        .execute()
        .await
        .unwrap();
    }

    #[test]
    fn link_confluence_parses_pasted_issue_and_page_urls() {
        let cmd = LinkConfluenceCommand::try_parse_from([
            "confluence",
            "https://example.atlassian.net/browse/PROJ-42",
            "https://example.atlassian.net/wiki/spaces/ENG/pages/12345/Design+Spec",
            "--app-id",
            "app-1",
            "--dry-run",
        ])
        .unwrap();
        assert_eq!(cmd.key, "PROJ-42");
        assert_eq!(cmd.page, "12345");
        assert_eq!(cmd.app_id.as_deref(), Some("app-1"));
        assert!(cmd.dry_run);
        // Drain thread-local parsed URLs so other tests aren't affected.
        let _ = pasted_url::take_parsed_urls();
    }
}
