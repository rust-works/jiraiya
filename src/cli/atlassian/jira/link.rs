//! CLI commands for JIRA issue links.

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

use std::io::{self, BufRead, Write};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::{JiraIssueLink, JiraLinkType, JiraRemoteIssueLink};
use crate::atlassian::request_url::path_segment;
use crate::cli::atlassian::format::{print_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{safe_println, safe_writeln};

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
}

impl CreateLinkCommand {
    /// Creates the issue link.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_create_link(&client, &self.r#type, &self.inward, &self.outward).await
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
        let mut reader = io::BufReader::new(io::stdin());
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
    let link = client
        .create_remote_issue_link(
            &cmd.key,
            &cmd.url,
            &cmd.title,
            cmd.summary.as_deref(),
            cmd.relationship.as_deref(),
            cmd.global_id.as_deref(),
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
        let mut reader = io::BufReader::new(io::stdin());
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

/// Creates a link between two issues.
async fn run_create_link(
    client: &AtlassianClient,
    link_type: &str,
    inward: &str,
    outward: &str,
) -> Result<()> {
    client.create_issue_link(link_type, inward, outward).await?;
    safe_println!(
        "Linked {} {} {} (type: {}).",
        inward,
        format_link_direction(link_type),
        outward,
        link_type
    );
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
        assert!(run_create_link(&client, "Blocks", "PROJ-1", "PROJ-2")
            .await
            .is_ok());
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
        let err = run_create_link(&client, "Bad", "PROJ-1", "PROJ-2")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"));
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
}
