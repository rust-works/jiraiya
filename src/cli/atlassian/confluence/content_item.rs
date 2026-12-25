//! CLI commands for Confluence Cloud whiteboards, databases and Smart Links
//! (embeds): create, get and delete (rust-works/jiraiya#465).
//!
//! All three content types live in the Confluence Cloud content tree alongside
//! pages and folders. Deleting one moves only that item to the space's trash:
//! any child content under it moves up to its parent. Already-trashed or
//! non-current items are refused so nothing is ever purged.

use std::io::{self, BufRead, Write};

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::confluence_types::{
    ConfluenceContentItem, NewContentItem, NewContentItemOptions, TreeContentKind,
};
use crate::cli::atlassian::format::{write_listing, Cell, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_writeln};

// ── Whiteboards ─────────────────────────────────────────────────────

/// Creates, reads and deletes Confluence whiteboards.
#[derive(Parser)]
pub struct WhiteboardCommand {
    /// The whiteboard subcommand to execute.
    #[command(subcommand)]
    pub command: WhiteboardSubcommands,
}

/// Whiteboard subcommands.
#[derive(Subcommand)]
pub enum WhiteboardSubcommands {
    /// Creates a whiteboard and prints its ID (mirrors the `confluence_whiteboard_create` MCP tool).
    ///
    /// Without `--parent`, Confluence puts the whiteboard under the space's
    /// home page. `--private` creates a whiteboard only you can view and edit.
    /// `--template` applies a Confluence whiteboard template key (for example
    /// `2x2-prioritization` or `kanban-board`), and `--locale` sets the
    /// template language (for example `en-US`).
    Create(CreateWhiteboardCommand),
    /// Shows a whiteboard: its title, status, space, parent, ancestors and web link (mirrors the `confluence_whiteboard_get` MCP tool).
    Get(GetWhiteboardCommand),
    /// Moves a whiteboard to the trash (mirrors the `confluence_whiteboard_delete` MCP tool).
    ///
    /// Only the whiteboard is deleted: Confluence moves any child content
    /// under it up to its parent. A whiteboard already in the trash is
    /// refused, as jiraiya does not purge whiteboards.
    Delete(DeleteWhiteboardCommand),
}

impl WhiteboardCommand {
    /// Executes the whiteboard command.
    pub async fn execute(self) -> Result<()> {
        let (client, instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = crate::cli::confirm::stdin_reader();
        let mut writer = io::stdout();
        match self.command {
            WhiteboardSubcommands::Create(cmd) => cmd.run(&api, &mut writer).await,
            WhiteboardSubcommands::Get(cmd) => cmd.run(&api, &mut writer).await,
            WhiteboardSubcommands::Delete(cmd) => {
                cmd.run(&api, &instance_url, &mut reader, &mut writer).await
            }
        }
    }
}

/// Creates a Confluence whiteboard.
#[derive(Parser)]
pub struct CreateWhiteboardCommand {
    /// Space key (e.g., "ENG"). Also takes a URL in the space.
    #[arg(long, value_parser = pasted_url::space_key)]
    pub space: String,

    /// Whiteboard title. Must not be blank.
    #[arg(long)]
    pub title: String,

    /// ID of the parent page, folder or content item (e.g., 12345678). Also takes its URL.
    #[arg(long, value_parser = pasted_url::page_id)]
    pub parent: Option<String>,

    /// Creates a private whiteboard that only you can view and edit.
    #[arg(long)]
    pub private: bool,

    /// Whiteboard template key (e.g., "2x2-prioritization", "kanban-board").
    #[arg(long, value_name = "KEY")]
    pub template: Option<String>,

    /// Locale for `--template` (e.g., "en-US", "de-DE"). Requires `--template`.
    #[arg(long, requires = "template")]
    pub locale: Option<String>,

    /// Shows what would be sent without creating. Makes the create's checks:
    /// reads the space and the parent.
    #[arg(long)]
    pub dry_run: bool,
}

impl CreateWhiteboardCommand {
    /// Creates the whiteboard, or with `--dry-run` shows the request.
    async fn run(self, api: &ConfluenceApi, writer: &mut (dyn Write + Send)) -> Result<()> {
        run_create(
            TreeContentKind::Whiteboard,
            &self.space,
            &self.title,
            self.parent.as_deref(),
            NewContentItemOptions {
                private: self.private,
                template_key: self.template,
                locale: self.locale,
                embed_url: None,
            },
            self.dry_run,
            api,
            writer,
        )
        .await
    }
}

/// Shows a Confluence whiteboard.
#[derive(Parser)]
pub struct GetWhiteboardCommand {
    /// Whiteboard ID (e.g., 12345678). Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub id: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl GetWhiteboardCommand {
    /// Reads the whiteboard and writes it in the chosen format.
    async fn run(self, api: &ConfluenceApi, writer: &mut (dyn Write + Send)) -> Result<()> {
        run_get(
            TreeContentKind::Whiteboard,
            &self.id,
            &self.output,
            api,
            writer,
        )
        .await
    }
}

/// Moves a Confluence whiteboard to the trash.
#[derive(Parser)]
pub struct DeleteWhiteboardCommand {
    /// Whiteboard ID (e.g., 12345678). Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub id: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what the delete would do without doing it. Reads the whiteboard
    /// to name it and check its status.
    #[arg(long)]
    pub dry_run: bool,
}

impl DeleteWhiteboardCommand {
    /// Asks first (unless `--force`), then moves the whiteboard to the trash.
    async fn run(
        self,
        api: &ConfluenceApi,
        instance_url: &str,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        run_delete(
            TreeContentKind::Whiteboard,
            &self.id,
            self.force,
            self.dry_run,
            api,
            instance_url,
            reader,
            writer,
        )
        .await
    }
}

// ── Databases ───────────────────────────────────────────────────────

/// Creates, reads and deletes Confluence databases.
#[derive(Parser)]
pub struct DatabaseCommand {
    /// The database subcommand to execute.
    #[command(subcommand)]
    pub command: DatabaseSubcommands,
}

/// Database subcommands.
#[derive(Subcommand)]
pub enum DatabaseSubcommands {
    /// Creates a database and prints its ID (mirrors the `confluence_database_create` MCP tool).
    ///
    /// Without `--parent`, Confluence puts the database under the space's home
    /// page. `--private` creates a database only you can view and edit.
    Create(CreateDatabaseCommand),
    /// Shows a database: its title, status, space, parent, ancestors and web link (mirrors the `confluence_database_get` MCP tool).
    Get(GetDatabaseCommand),
    /// Moves a database to the trash (mirrors the `confluence_database_delete` MCP tool).
    ///
    /// Only the database is deleted: Confluence moves any child content under
    /// it up to its parent. A database already in the trash is refused, as
    /// jiraiya does not purge databases.
    Delete(DeleteDatabaseCommand),
}

impl DatabaseCommand {
    /// Executes the database command.
    pub async fn execute(self) -> Result<()> {
        let (client, instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = crate::cli::confirm::stdin_reader();
        let mut writer = io::stdout();
        match self.command {
            DatabaseSubcommands::Create(cmd) => cmd.run(&api, &mut writer).await,
            DatabaseSubcommands::Get(cmd) => cmd.run(&api, &mut writer).await,
            DatabaseSubcommands::Delete(cmd) => {
                cmd.run(&api, &instance_url, &mut reader, &mut writer).await
            }
        }
    }
}

/// Creates a Confluence database.
#[derive(Parser)]
pub struct CreateDatabaseCommand {
    /// Space key (e.g., "ENG"). Also takes a URL in the space.
    #[arg(long, value_parser = pasted_url::space_key)]
    pub space: String,

    /// Database title. Must not be blank.
    #[arg(long)]
    pub title: String,

    /// ID of the parent page, folder or content item (e.g., 12345678). Also takes its URL.
    #[arg(long, value_parser = pasted_url::page_id)]
    pub parent: Option<String>,

    /// Creates a private database that only you can view and edit.
    #[arg(long)]
    pub private: bool,

    /// Shows what would be sent without creating. Makes the create's checks:
    /// reads the space and the parent.
    #[arg(long)]
    pub dry_run: bool,
}

impl CreateDatabaseCommand {
    /// Creates the database, or with `--dry-run` shows the request.
    async fn run(self, api: &ConfluenceApi, writer: &mut (dyn Write + Send)) -> Result<()> {
        run_create(
            TreeContentKind::Database,
            &self.space,
            &self.title,
            self.parent.as_deref(),
            NewContentItemOptions {
                private: self.private,
                ..NewContentItemOptions::default()
            },
            self.dry_run,
            api,
            writer,
        )
        .await
    }
}

/// Shows a Confluence database.
#[derive(Parser)]
pub struct GetDatabaseCommand {
    /// Database ID (e.g., 12345678). Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub id: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl GetDatabaseCommand {
    /// Reads the database and writes it in the chosen format.
    async fn run(self, api: &ConfluenceApi, writer: &mut (dyn Write + Send)) -> Result<()> {
        run_get(
            TreeContentKind::Database,
            &self.id,
            &self.output,
            api,
            writer,
        )
        .await
    }
}

/// Moves a Confluence database to the trash.
#[derive(Parser)]
pub struct DeleteDatabaseCommand {
    /// Database ID (e.g., 12345678). Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub id: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what the delete would do without doing it. Reads the database to
    /// name it and check its status.
    #[arg(long)]
    pub dry_run: bool,
}

impl DeleteDatabaseCommand {
    /// Asks first (unless `--force`), then moves the database to the trash.
    async fn run(
        self,
        api: &ConfluenceApi,
        instance_url: &str,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        run_delete(
            TreeContentKind::Database,
            &self.id,
            self.force,
            self.dry_run,
            api,
            instance_url,
            reader,
            writer,
        )
        .await
    }
}

// ── Smart Links (embeds) ────────────────────────────────────────────

/// Creates, reads and deletes Confluence Smart Links (embeds).
#[derive(Parser)]
pub struct SmartLinkCommand {
    /// The Smart Link subcommand to execute.
    #[command(subcommand)]
    pub command: SmartLinkSubcommands,
}

/// Smart Link subcommands.
#[derive(Subcommand)]
pub enum SmartLinkSubcommands {
    /// Creates a Smart Link in the content tree and prints its ID (mirrors the `confluence_smart_link_create` MCP tool).
    ///
    /// Without `--parent`, Confluence puts the Smart Link under the space's
    /// home page. `--url` must be an `http://` or `https://` URL.
    Create(CreateSmartLinkCommand),
    /// Shows a Smart Link: its title, status, space, parent, embedded URL, ancestors and web link (mirrors the `confluence_smart_link_get` MCP tool).
    Get(GetSmartLinkCommand),
    /// Moves a Smart Link to the trash (mirrors the `confluence_smart_link_delete` MCP tool).
    ///
    /// Only the Smart Link is deleted: Confluence moves any child content
    /// under it up to its parent. A Smart Link already in the trash is
    /// refused, as jiraiya does not purge Smart Links.
    Delete(DeleteSmartLinkCommand),
}

impl SmartLinkCommand {
    /// Executes the Smart Link command.
    pub async fn execute(self) -> Result<()> {
        let (client, instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = crate::cli::confirm::stdin_reader();
        let mut writer = io::stdout();
        match self.command {
            SmartLinkSubcommands::Create(cmd) => cmd.run(&api, &mut writer).await,
            SmartLinkSubcommands::Get(cmd) => cmd.run(&api, &mut writer).await,
            SmartLinkSubcommands::Delete(cmd) => {
                cmd.run(&api, &instance_url, &mut reader, &mut writer).await
            }
        }
    }
}

/// Creates a Confluence Smart Link in the content tree.
#[derive(Parser)]
pub struct CreateSmartLinkCommand {
    /// Space key (e.g., "ENG"). Also takes a URL in the space.
    #[arg(long, value_parser = pasted_url::space_key)]
    pub space: String,

    /// Smart Link title. Must not be blank.
    #[arg(long)]
    pub title: String,

    /// Target `http://` or `https://` URL the Smart Link embeds.
    #[arg(long)]
    pub url: String,

    /// ID of the parent page, folder or content item (e.g., 12345678). Also takes its URL.
    #[arg(long, value_parser = pasted_url::page_id)]
    pub parent: Option<String>,

    /// Shows what would be sent without creating. Makes the create's checks:
    /// reads the space and the parent.
    #[arg(long)]
    pub dry_run: bool,
}

impl CreateSmartLinkCommand {
    /// Creates the Smart Link, or with `--dry-run` shows the request.
    async fn run(self, api: &ConfluenceApi, writer: &mut (dyn Write + Send)) -> Result<()> {
        run_create(
            TreeContentKind::SmartLink,
            &self.space,
            &self.title,
            self.parent.as_deref(),
            NewContentItemOptions {
                embed_url: Some(self.url),
                ..NewContentItemOptions::default()
            },
            self.dry_run,
            api,
            writer,
        )
        .await
    }
}

/// Shows a Confluence Smart Link.
#[derive(Parser)]
pub struct GetSmartLinkCommand {
    /// Smart Link ID (e.g., 12345678). Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub id: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl GetSmartLinkCommand {
    /// Reads the Smart Link and writes it in the chosen format.
    async fn run(self, api: &ConfluenceApi, writer: &mut (dyn Write + Send)) -> Result<()> {
        run_get(
            TreeContentKind::SmartLink,
            &self.id,
            &self.output,
            api,
            writer,
        )
        .await
    }
}

/// Moves a Confluence Smart Link to the trash.
#[derive(Parser)]
pub struct DeleteSmartLinkCommand {
    /// Smart Link ID (e.g., 12345678). Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub id: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what the delete would do without doing it. Reads the Smart Link
    /// to name it and check its status.
    #[arg(long)]
    pub dry_run: bool,
}

impl DeleteSmartLinkCommand {
    /// Asks first (unless `--force`), then moves the Smart Link to the trash.
    async fn run(
        self,
        api: &ConfluenceApi,
        instance_url: &str,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        run_delete(
            TreeContentKind::SmartLink,
            &self.id,
            self.force,
            self.dry_run,
            api,
            instance_url,
            reader,
            writer,
        )
        .await
    }
}

// ── Shared helpers ──────────────────────────────────────────────────

/// Shared create runner for whiteboards, databases and Smart Links.
#[allow(clippy::too_many_arguments)]
async fn run_create(
    kind: TreeContentKind,
    space: &str,
    title: &str,
    parent: Option<&str>,
    options: NewContentItemOptions,
    dry_run: bool,
    api: &ConfluenceApi,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let new = api
        .check_new_content_item(kind, space, title, parent, options)
        .await?;
    if dry_run {
        return write_create_dry_run(&new, writer);
    }
    let item = api.create_content_item(&new).await?;
    safe_writeln!(writer, "{}", item.id)?;
    Ok(())
}

/// Writes what a whiteboard, database or Smart Link create would send.
fn write_create_dry_run(new: &NewContentItem, writer: &mut (dyn Write + Send)) -> Result<()> {
    let noun = new.kind.noun();
    let parent = match &new.parent_id {
        Some(parent) => format!("  Parent ID:  {parent}"),
        None => "  Parent:     the space's home page".to_string(),
    };
    let mut lines = vec![
        format!("Dry run — would create {noun}:"),
        format!("  Space:      {} (ID {})", new.space_key, new.space_id),
        format!("  Title:      {}", terminal::line(&new.title)),
        parent,
    ];
    if new.private {
        lines.push("  Private:    yes (visible only to you)".to_string());
    }
    if let Some(template) = &new.template_key {
        lines.push(format!("  Template:   {}", terminal::line(template)));
    }
    if let Some(locale) = &new.locale {
        lines.push(format!("  Locale:     {}", terminal::line(locale)));
    }
    if let Some(embed_url) = &new.embed_url {
        lines.push(format!("  Embed URL:  {}", terminal::line(embed_url)));
    }
    let body = terminal::json(&serde_json::to_string_pretty(&new.body())?);
    lines.push(String::new());
    lines.push(format!("POST {}", new.path()));
    lines.push(body);
    safe_writeln!(writer, "{}", lines.join("\n"))?;
    Ok(())
}

/// Shared get runner for whiteboards, databases and Smart Links.
async fn run_get(
    kind: TreeContentKind,
    id: &str,
    output: &OutputFormat,
    api: &ConfluenceApi,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let item = api.get_content_item(kind, id).await?;
    write_listing(&item, output, writer, || item_listing(kind, &item))
}

/// A whiteboard, database or Smart Link as a two-column table of its fields.
fn item_listing(kind: TreeContentKind, item: &ConfluenceContentItem) -> Listing {
    let space = match &item.space_key {
        Some(key) => format!("{key} (ID {})", item.space_id),
        None => item.space_id.clone(),
    };
    let ancestors = (!item.ancestors.is_empty()).then(|| {
        item.ancestors
            .iter()
            .map(|a| format!("{} {}", a.content_type, a.id))
            .collect::<Vec<_>>()
            .join(" > ")
    });
    let mut rows = vec![
        ("ID", Cell::new(&item.id)),
        ("TYPE", Cell::new(&item.content_type)),
        ("TITLE", Cell::new(&item.title)),
        ("STATUS", Cell::new(&item.status)),
        ("SPACE", Cell::new(space)),
        ("PARENT", Cell::optional(item.parent())),
    ];
    if kind == TreeContentKind::SmartLink || item.embed_url.is_some() {
        rows.push(("EMBED URL", Cell::optional(item.embed_url.as_deref())));
    }
    rows.push(("ANCESTORS", Cell::optional(ancestors)));
    rows.push(("URL", Cell::optional(item.url.as_deref())));
    Listing::new(Table::fields(rows))
}

/// Shared delete runner for whiteboards, databases and Smart Links.
#[allow(clippy::too_many_arguments)]
async fn run_delete(
    kind: TreeContentKind,
    id: &str,
    force: bool,
    dry_run: bool,
    api: &ConfluenceApi,
    instance_url: &str,
    reader: &mut (dyn BufRead + Send),
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let noun = kind.noun();
    if !force || dry_run {
        let item = api.plan_content_item_delete(kind, id).await.map_err(|e| {
            if dry_run {
                e.context(format!("Deleting {noun} {id} would be refused"))
            } else {
                e
            }
        })?;
        let title = terminal::line(&item.title);
        let to = terminal::line(&item.children_destination());
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &format!(
                    "Move {noun} {id} ({title}) to the trash? Any child content under it is not \
                     deleted: it moves up to {to}. [y/N] "
                ),
                dry_run_message: &format!(
                    "Would move {noun} {id} ({title}) to the trash. Any child content under it \
                     would move up to {to}, not be deleted."
                ),
                force,
                dry_run,
            },
            reader,
            writer,
        )?;
        if outcome != GuardOutcome::Proceed {
            return Ok(());
        }
    }

    // Re-read just before deleting so an item trashed while the prompt waited
    // is not sent a second DELETE.
    let item = api.delete_content_item(kind, id).await?;
    let to = terminal::line(&item.children_destination());
    let title = terminal::line(&item.title);
    let message = format!(
        "Moved {noun} {id} ({title}) to the trash on {instance_url}. Any child content under it \
         moved up to {to}."
    );
    safe_writeln!(writer, "{message}")?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use crate::atlassian::confluence_types::FolderAncestor;
    use std::io::Cursor;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap())
    }

    async fn mount_space(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .and(query_param("keys", "ENG"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{"id": "98765", "key": "ENG", "name": "Engineering"}]
            })))
            .mount(server)
            .await;
    }

    async fn mount_item(server: &MockServer, kind: TreeContentKind, id: &str, status: &str) {
        let mut body = serde_json::json!({
            "id": id,
            "type": kind.content_type(),
            "title": "Demo",
            "status": status,
            "spaceId": "98765",
            "parentId": "100",
            "parentType": "page",
            "_links": { "webui": format!("/spaces/ENG/{}/{id}", kind.content_type()) }
        });
        if kind == TreeContentKind::SmartLink {
            body["embedUrl"] = serde_json::Value::String("https://example.com/spec".to_string());
        }
        Mock::given(method("GET"))
            .and(path(format!("/wiki/api/v2/{}/{id}", kind.collection())))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "98765",
                "key": "ENG",
                "name": "Engineering"
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!(
                "/wiki/api/v2/{}/{id}/ancestors",
                kind.collection()
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{"id": "100", "type": "page"}]
            })))
            .mount(server)
            .await;
    }

    async fn count_method(server: &MockServer, http_method: &str) -> usize {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == http_method)
            .count()
    }

    #[tokio::test]
    async fn whiteboard_create_prints_id_and_dry_run_shows_all_fields() {
        let server = MockServer::start().await;
        mount_space(&server).await;
        crate::test_support::mount_parent(&server, "100", "current", 98765, "ENG").await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/whiteboards"))
            .and(query_param("private", "true"))
            .and(body_json(serde_json::json!({
                "spaceId": "98765",
                "title": "Arch",
                "parentId": "100",
                "templateKey": "kanban-board",
                "locale": "en-US"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "701", "type": "whiteboard", "title": "Arch", "status": "current",
                "spaceId": "98765"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut dry = Vec::new();
        CreateWhiteboardCommand {
            space: "ENG".to_string(),
            title: "Arch".to_string(),
            parent: Some("100".to_string()),
            private: true,
            template: Some("kanban-board".to_string()),
            locale: Some("en-US".to_string()),
            dry_run: true,
        }
        .run(&api(&server), &mut dry)
        .await
        .unwrap();
        let dry = String::from_utf8(dry).unwrap();
        assert!(
            dry.starts_with("Dry run — would create whiteboard:\n"),
            "{dry}"
        );
        assert!(
            dry.contains("  Private:    yes (visible only to you)\n"),
            "{dry}"
        );
        assert!(dry.contains("  Template:   kanban-board\n"), "{dry}");
        assert!(dry.contains("  Locale:     en-US\n"), "{dry}");
        assert!(
            dry.contains("POST /wiki/api/v2/whiteboards?private=true\n"),
            "{dry}"
        );
        assert_eq!(count_method(&server, "POST").await, 0);

        let mut out = Vec::new();
        CreateWhiteboardCommand {
            space: "ENG".to_string(),
            title: "Arch".to_string(),
            parent: Some("100".to_string()),
            private: true,
            template: Some("kanban-board".to_string()),
            locale: Some("en-US".to_string()),
            dry_run: false,
        }
        .run(&api(&server), &mut out)
        .await
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "701\n");
    }

    #[tokio::test]
    async fn database_and_smart_link_create_and_dry_run_work() {
        let server = MockServer::start().await;
        mount_space(&server).await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/databases"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "702", "type": "database", "title": "Tasks", "status": "current",
                "spaceId": "98765"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/embeds"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "703", "type": "embed", "title": "Spec", "status": "current",
                "spaceId": "98765", "embedUrl": "https://example.com/spec"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut db_out = Vec::new();
        CreateDatabaseCommand {
            space: "ENG".to_string(),
            title: "Tasks".to_string(),
            parent: None,
            private: false,
            dry_run: false,
        }
        .run(&api(&server), &mut db_out)
        .await
        .unwrap();
        assert_eq!(String::from_utf8(db_out).unwrap(), "702\n");

        let mut sl_dry = Vec::new();
        CreateSmartLinkCommand {
            space: "ENG".to_string(),
            title: "Spec".to_string(),
            url: "https://example.com/spec".to_string(),
            parent: None,
            dry_run: true,
        }
        .run(&api(&server), &mut sl_dry)
        .await
        .unwrap();
        let sl_dry = String::from_utf8(sl_dry).unwrap();
        assert!(
            sl_dry.contains("  Parent:     the space's home page\n"),
            "{sl_dry}"
        );
        assert!(
            sl_dry.contains("  Embed URL:  https://example.com/spec\n"),
            "{sl_dry}"
        );
        assert!(sl_dry.contains("POST /wiki/api/v2/embeds\n"), "{sl_dry}");

        let mut sl_out = Vec::new();
        CreateSmartLinkCommand {
            space: "ENG".to_string(),
            title: "Spec".to_string(),
            url: "https://example.com/spec".to_string(),
            parent: None,
            dry_run: false,
        }
        .run(&api(&server), &mut sl_out)
        .await
        .unwrap();
        assert_eq!(String::from_utf8(sl_out).unwrap(), "703\n");
    }

    #[tokio::test]
    async fn get_writes_table_and_yaml_for_whiteboard_database_and_smart_link() {
        let server = MockServer::start().await;
        mount_item(&server, TreeContentKind::Whiteboard, "701", "current").await;
        mount_item(&server, TreeContentKind::Database, "702", "current").await;
        mount_item(&server, TreeContentKind::SmartLink, "703", "current").await;

        let mut wb = Vec::new();
        GetWhiteboardCommand {
            id: "701".to_string(),
            output: OutputFormat::Table,
        }
        .run(&api(&server), &mut wb)
        .await
        .unwrap();
        let wb = String::from_utf8(wb).unwrap();
        assert!(wb.contains("TYPE       whiteboard\n"), "{wb}");
        assert!(wb.contains("SPACE      ENG (ID 98765)\n"), "{wb}");
        assert!(wb.contains("ANCESTORS  page 100\n"), "{wb}");
        assert!(!wb.contains("EMBED URL"), "{wb}");

        let mut db = Vec::new();
        GetDatabaseCommand {
            id: "702".to_string(),
            output: OutputFormat::Yaml,
        }
        .run(&api(&server), &mut db)
        .await
        .unwrap();
        let db = String::from_utf8(db).unwrap();
        assert!(db.contains("type: database"), "{db}");
        assert!(db.contains("space_key: ENG"), "{db}");

        let mut sl = Vec::new();
        GetSmartLinkCommand {
            id: "703".to_string(),
            output: OutputFormat::Table,
        }
        .run(&api(&server), &mut sl)
        .await
        .unwrap();
        let sl = String::from_utf8(sl).unwrap();
        assert!(sl.contains("TYPE       embed\n"), "{sl}");
        assert!(sl.contains("EMBED URL  https://example.com/spec\n"), "{sl}");

        let mut jsonl = Vec::new();
        GetSmartLinkCommand {
            id: "703".to_string(),
            output: OutputFormat::Jsonl,
        }
        .run(&api(&server), &mut jsonl)
        .await
        .unwrap();
        let jsonl = String::from_utf8(jsonl).unwrap();
        assert_eq!(jsonl.lines().count(), 1, "{jsonl}");
        let parsed: serde_json::Value = serde_json::from_str(&jsonl).unwrap();
        assert_eq!(parsed["id"], "703");
        assert_eq!(parsed["embed_url"], "https://example.com/spec");
    }

    #[test]
    fn table_marks_missing_fields() {
        let item = ConfluenceContentItem {
            id: "701".to_string(),
            content_type: "database".to_string(),
            title: "Old".to_string(),
            status: "trashed".to_string(),
            space_key: None,
            space_id: "98765".to_string(),
            parent_id: None,
            parent_type: None,
            embed_url: None,
            author_id: None,
            owner_id: None,
            created_at: None,
            ancestors: vec![FolderAncestor {
                id: "10".to_string(),
                content_type: "page".to_string(),
            }],
            url: None,
        };
        let table = item_listing(TreeContentKind::Database, &item).table_view();
        assert!(table.contains("SPACE      98765\n"), "{table}");
        assert!(table.contains("PARENT     -\n"), "{table}");
        assert!(table.contains("ANCESTORS  page 10\n"), "{table}");
        assert!(table.contains("URL        -\n"), "{table}");
    }

    #[tokio::test]
    async fn delete_confirms_aborts_forces_dry_runs_and_refuses_trashed() {
        // Yes -> deletes.
        let server = MockServer::start().await;
        mount_item(&server, TreeContentKind::Whiteboard, "701", "current").await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/whiteboards/701"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let mut reader = Cursor::new(b"y\n".to_vec());
        let mut out = Vec::new();
        DeleteWhiteboardCommand {
            id: "701".to_string(),
            force: false,
            dry_run: false,
        }
        .run(
            &api(&server),
            "https://example.atlassian.net",
            &mut reader,
            &mut out,
        )
        .await
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains("Move whiteboard 701 (Demo) to the trash?"),
            "{out}"
        );
        assert!(
            out.contains(
                "Moved whiteboard 701 (Demo) to the trash on https://example.atlassian.net."
            ),
            "{out}"
        );

        // No -> deletes nothing.
        let server_no = MockServer::start().await;
        mount_item(&server_no, TreeContentKind::Database, "702", "current").await;
        let mut reader = Cursor::new(b"n\n".to_vec());
        let mut out = Vec::new();
        DeleteDatabaseCommand {
            id: "702".to_string(),
            force: false,
            dry_run: false,
        }
        .run(
            &api(&server_no),
            "https://example.atlassian.net",
            &mut reader,
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(count_method(&server_no, "DELETE").await, 0);

        // Dry run -> prints message, sends no DELETE.
        let server_dry = MockServer::start().await;
        mount_item(&server_dry, TreeContentKind::SmartLink, "703", "current").await;
        let mut reader = Cursor::new(Vec::new());
        let mut out = Vec::new();
        DeleteSmartLinkCommand {
            id: "703".to_string(),
            force: false,
            dry_run: true,
        }
        .run(
            &api(&server_dry),
            "https://example.atlassian.net",
            &mut reader,
            &mut out,
        )
        .await
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains("Would move Smart Link 703 (Demo) to the trash."),
            "{out}"
        );
        assert_eq!(count_method(&server_dry, "DELETE").await, 0);

        // Trashed item refused on both dry-run and non-dry-run.
        let server_trashed = MockServer::start().await;
        mount_item(
            &server_trashed,
            TreeContentKind::Whiteboard,
            "701",
            "trashed",
        )
        .await;
        for (force, dry_run) in [(false, true), (false, false), (true, false)] {
            let mut reader = Cursor::new(b"y\n".to_vec());
            let mut out = Vec::new();
            let err = DeleteWhiteboardCommand {
                id: "701".to_string(),
                force,
                dry_run,
            }
            .run(
                &api(&server_trashed),
                "https://example.atlassian.net",
                &mut reader,
                &mut out,
            )
            .await
            .unwrap_err();
            let text = format!("{err:#}");
            assert!(text.contains("already in the trash"), "{text}");
            assert_eq!(
                text.contains("Deleting whiteboard 701 would be refused"),
                dry_run,
                "{text}"
            );
        }
        assert_eq!(count_method(&server_trashed, "DELETE").await, 0);
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn execute_dispatches_each_subcommand_for_all_three_types() {
        use crate::atlassian::auth::{
            ATLASSIAN_API_TOKEN, ATLASSIAN_EMAIL, ATLASSIAN_INSTANCE_URL,
        };

        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let server = MockServer::start().await;
        mount_space(&server).await;
        mount_item(&server, TreeContentKind::Whiteboard, "701", "current").await;
        mount_item(&server, TreeContentKind::Database, "702", "current").await;
        mount_item(&server, TreeContentKind::SmartLink, "703", "current").await;
        std::env::set_var(ATLASSIAN_INSTANCE_URL, server.uri());
        std::env::set_var(ATLASSIAN_EMAIL, "user@test.com");
        crate::test_support::redirect_home();
        std::env::set_var(ATLASSIAN_API_TOKEN, "fake-token");

        let results = vec![
            WhiteboardCommand {
                command: WhiteboardSubcommands::Create(CreateWhiteboardCommand {
                    space: "ENG".to_string(),
                    title: "W".to_string(),
                    parent: None,
                    private: false,
                    template: None,
                    locale: None,
                    dry_run: true,
                }),
            }
            .execute()
            .await,
            WhiteboardCommand {
                command: WhiteboardSubcommands::Get(GetWhiteboardCommand {
                    id: "701".to_string(),
                    output: OutputFormat::Json,
                }),
            }
            .execute()
            .await,
            WhiteboardCommand {
                command: WhiteboardSubcommands::Delete(DeleteWhiteboardCommand {
                    id: "701".to_string(),
                    force: false,
                    dry_run: true,
                }),
            }
            .execute()
            .await,
            DatabaseCommand {
                command: DatabaseSubcommands::Create(CreateDatabaseCommand {
                    space: "ENG".to_string(),
                    title: "D".to_string(),
                    parent: None,
                    private: false,
                    dry_run: true,
                }),
            }
            .execute()
            .await,
            DatabaseCommand {
                command: DatabaseSubcommands::Get(GetDatabaseCommand {
                    id: "702".to_string(),
                    output: OutputFormat::Json,
                }),
            }
            .execute()
            .await,
            DatabaseCommand {
                command: DatabaseSubcommands::Delete(DeleteDatabaseCommand {
                    id: "702".to_string(),
                    force: false,
                    dry_run: true,
                }),
            }
            .execute()
            .await,
            SmartLinkCommand {
                command: SmartLinkSubcommands::Create(CreateSmartLinkCommand {
                    space: "ENG".to_string(),
                    title: "S".to_string(),
                    url: "https://example.com".to_string(),
                    parent: None,
                    dry_run: true,
                }),
            }
            .execute()
            .await,
            SmartLinkCommand {
                command: SmartLinkSubcommands::Get(GetSmartLinkCommand {
                    id: "703".to_string(),
                    output: OutputFormat::Json,
                }),
            }
            .execute()
            .await,
            SmartLinkCommand {
                command: SmartLinkSubcommands::Delete(DeleteSmartLinkCommand {
                    id: "703".to_string(),
                    force: false,
                    dry_run: true,
                }),
            }
            .execute()
            .await,
        ];

        std::env::remove_var(ATLASSIAN_INSTANCE_URL);
        std::env::remove_var(ATLASSIAN_EMAIL);
        crate::test_support::restore_home();
        std::env::remove_var(ATLASSIAN_API_TOKEN);

        for result in results {
            result.unwrap();
        }
        assert_eq!(count_method(&server, "POST").await, 0);
        assert_eq!(count_method(&server, "DELETE").await, 0);
    }
}
