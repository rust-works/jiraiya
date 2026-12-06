//! CLI commands for Confluence content and space properties
//! (rust-works/jiraiya#466).

use std::io::{BufRead, Read, Write};

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};

use crate::atlassian::confluence_api::{
    ConfluenceApi, ConfluenceProperty, ConfluencePropertyEntity, ConfluencePropertyListPage,
    DEFAULT_PROPERTY_LIST_LIMIT,
};
use crate::cli::atlassian::format::{print_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_writeln};

/// Manages Confluence content and space properties.
#[derive(Parser)]
pub struct PropertyCommand {
    /// The property subcommand to execute.
    #[command(subcommand)]
    pub command: PropertySubcommands,
}

/// Confluence property subcommands.
#[derive(Subcommand)]
pub enum PropertySubcommands {
    /// Lists properties on a Confluence page, blog post, comment or space (mirrors the `confluence_property_list` MCP tool).
    ///
    /// Pass exactly one of `--page`, `--blog`, `--comment` or `--space` to
    /// choose the target. `--page`, `--blog` and `--space` also accept a pasted
    /// Confluence URL. Confluence Cloud only.
    List(ListCommand),
    /// Fetches a Confluence property by key (mirrors the `confluence_property_get` MCP tool).
    ///
    /// Outputs JSON by default (`{"id", "key", "value", "version"}`), or YAML,
    /// JSON Lines or a table via `-o`. Confluence Cloud only.
    Get(GetCommand),
    /// Creates or updates a Confluence property (mirrors the `confluence_property_set` MCP tool).
    ///
    /// Supply valid JSON with `--value <JSON>` or `--file <PATH>` (`-` reads
    /// standard input). Strings must be JSON-quoted (for example `"hello"`).
    /// Updating an existing key automatically increments its version number
    /// (and attaches `--message` when given). `--dry-run` prints the would-be
    /// request without writing anything. Confluence Cloud only.
    Set(SetCommand),
    /// Deletes a Confluence property by key (mirrors the `confluence_property_delete` MCP tool).
    ///
    /// Prompts for confirmation unless `--force` is passed. `--dry-run` prints
    /// the would-be request without deleting anything. Confluence Cloud only.
    Delete(DeleteCommand),
}

impl PropertyCommand {
    /// Executes the property command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            PropertySubcommands::List(cmd) => cmd.execute().await,
            PropertySubcommands::Get(cmd) => cmd.execute().await,
            PropertySubcommands::Set(cmd) => cmd.execute().await,
            PropertySubcommands::Delete(cmd) => cmd.execute().await,
        }
    }
}

/// Identifies which Confluence page, blog post, comment or space owns a property.
#[derive(Debug, Clone, Args)]
#[group(required = true, multiple = false)]
pub struct PropertyTargetArgs {
    /// Page ID (e.g. `123456`). Also takes the page's URL.
    #[arg(long, value_name = "ID", value_parser = pasted_url::page_id)]
    pub page: Option<String>,

    /// Blog post ID (e.g. `123456`). Also takes the blog post's URL.
    #[arg(long, value_name = "ID", value_parser = pasted_url::blog_post_id)]
    pub blog: Option<String>,

    /// Comment ID (footer or inline comment).
    #[arg(long, value_name = "ID")]
    pub comment: Option<String>,

    /// Space key (e.g. `ENG`) or numeric space ID. Also takes the space's URL.
    #[arg(long, value_name = "SPACE", value_parser = pasted_url::space_key)]
    pub space: Option<String>,
}

impl PropertyTargetArgs {
    /// Converts the chosen flag into a [`ConfluencePropertyEntity`].
    pub(crate) fn to_entity(&self) -> Result<ConfluencePropertyEntity> {
        if let Some(page) = &self.page {
            return Ok(ConfluencePropertyEntity::Page(page.clone()));
        }
        if let Some(blog) = &self.blog {
            return Ok(ConfluencePropertyEntity::Blog(blog.clone()));
        }
        if let Some(comment) = &self.comment {
            return Ok(ConfluencePropertyEntity::Comment(comment.clone()));
        }
        if let Some(space) = &self.space {
            return Ok(ConfluencePropertyEntity::Space(space.clone()));
        }
        bail!("Specify one of --page, --blog, --comment or --space")
    }
}

/// Lists properties on a Confluence entity.
#[derive(Parser)]
pub struct ListCommand {
    /// Target entity.
    #[command(flatten)]
    pub target: PropertyTargetArgs,

    /// Optional exact property key filter.
    #[arg(long, value_name = "KEY")]
    pub key: Option<String>,

    /// Maximum number of properties to return (0 for unlimited).
    #[arg(long, default_value_t = DEFAULT_PROPERTY_LIST_LIMIT)]
    pub limit: usize,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Fetches and displays properties.
    pub async fn execute(self) -> Result<()> {
        let entity = self.target.to_entity()?;
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        run_list_properties(&api, &entity, self.key.as_deref(), self.limit, &self.output).await
    }
}

/// Fetches a single Confluence property by key.
#[derive(Parser)]
pub struct GetCommand {
    /// Target entity.
    #[command(flatten)]
    pub target: PropertyTargetArgs,

    /// Property key to fetch.
    #[arg(value_name = "KEY")]
    pub property_key: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Json)]
    pub output: OutputFormat,
}

impl GetCommand {
    /// Fetches and displays the property.
    pub async fn execute(self) -> Result<()> {
        let entity = self.target.to_entity()?;
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        run_get_property(&api, &entity, &self.property_key, &self.output).await
    }
}

/// Creates or updates a Confluence property.
#[derive(Parser)]
#[command(group(
    clap::ArgGroup::new("value_source")
        .required(true)
        .args(["value", "file"]),
))]
pub struct SetCommand {
    /// Target entity.
    #[command(flatten)]
    pub target: PropertyTargetArgs,

    /// Property key to create or update.
    #[arg(value_name = "KEY")]
    pub property_key: String,

    /// JSON value to store (for example `{"enabled":true}` or `"text"`).
    #[arg(long, value_name = "JSON")]
    pub value: Option<String>,

    /// Read the JSON value from a file, or `-` for standard input.
    #[arg(long, value_name = "PATH")]
    pub file: Option<String>,

    /// Optional version message recorded when updating an existing property.
    #[arg(long, value_name = "TEXT")]
    pub message: Option<String>,

    /// Show the request that would be sent without writing the property.
    #[arg(long)]
    pub dry_run: bool,
}

impl SetCommand {
    /// Parses the JSON value and writes (or previews) the property.
    pub async fn execute(self) -> Result<()> {
        let entity = self.target.to_entity()?;
        let mut stdin = std::io::stdin();
        let value = read_json_value(self.value.as_deref(), self.file.as_deref(), &mut stdin)?;
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut stdout = std::io::stdout();
        run_set_property(
            &api,
            &entity,
            &self.property_key,
            &value,
            self.message.as_deref(),
            self.dry_run,
            &mut stdout,
        )
        .await
    }
}

/// Deletes a Confluence property by key.
#[derive(Parser)]
pub struct DeleteCommand {
    /// Target entity.
    #[command(flatten)]
    pub target: PropertyTargetArgs,

    /// Property key to delete.
    #[arg(value_name = "KEY")]
    pub property_key: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be deleted without deleting it.
    #[arg(long)]
    pub dry_run: bool,
}

impl DeleteCommand {
    /// Executes the delete command.
    pub async fn execute(self) -> Result<()> {
        let entity = self.target.to_entity()?;
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = std::io::BufReader::new(std::io::stdin());
        let mut writer = std::io::stdout();
        run_delete_property(
            &api,
            &entity,
            &self.property_key,
            self.force,
            self.dry_run,
            &mut reader,
            &mut writer,
        )
        .await
    }
}

/// Reads and validates a JSON value from `--value` or `--file` (`-` for stdin).
fn read_json_value(
    value: Option<&str>,
    file: Option<&str>,
    stdin: &mut dyn Read,
) -> Result<serde_json::Value> {
    let raw = match (value, file) {
        (Some(v), None) => v.to_string(),
        (None, Some("-")) => {
            let mut buf = String::new();
            stdin
                .read_to_string(&mut buf)
                .context("Failed to read JSON value from standard input")?;
            buf
        }
        (None, Some(path)) => std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read JSON value from {path}"))?,
        _ => bail!("Pass either --value or --file"),
    };
    serde_json::from_str(&raw)
        .context("Property value must be valid JSON (quote plain strings, e.g. '\"hello\"')")
}

/// Fetches and displays properties on `entity`.
async fn run_list_properties(
    api: &ConfluenceApi,
    entity: &ConfluencePropertyEntity,
    key_filter: Option<&str>,
    limit: usize,
    output: &OutputFormat,
) -> Result<()> {
    let page = api.list_properties(entity, key_filter, limit).await?;
    print_listing(&page, output, || properties_listing(&page))
}

/// Fetches and displays one property on `entity`.
async fn run_get_property(
    api: &ConfluenceApi,
    entity: &ConfluencePropertyEntity,
    property_key: &str,
    output: &OutputFormat,
) -> Result<()> {
    let prop = api.get_property(entity, property_key).await?;
    print_listing(&prop, output, || property_listing(&prop))
}

/// Sets (or previews setting) a property on `entity`.
async fn run_set_property(
    api: &ConfluenceApi,
    entity: &ConfluencePropertyEntity,
    property_key: &str,
    value: &serde_json::Value,
    message: Option<&str>,
    dry_run: bool,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    if dry_run {
        let plan = api
            .plan_set_property(entity, property_key, value, message)
            .await?;
        let pretty =
            serde_json::to_string_pretty(&plan.body).context("Failed to format property body")?;
        safe_writeln!(out, "Would {} {}", plan.method, plan.path)?;
        safe_writeln!(out, "{pretty}")?;
        return Ok(());
    }
    let (saved, outcome) = api
        .set_property(entity, property_key, value, message)
        .await?;
    let version_suffix = saved
        .version_number()
        .map_or_else(String::new, |v| format!(" (version {v})"));
    safe_writeln!(
        out,
        "{} property {} on {}{version_suffix}.",
        outcome.verb(),
        terminal::line(&saved.key),
        terminal::line(&entity.display_target()),
    )?;
    Ok(())
}

/// Deletes (or previews deleting) a property on `entity` with confirmation guard.
async fn run_delete_property(
    api: &ConfluenceApi,
    entity: &ConfluencePropertyEntity,
    property_key: &str,
    force: bool,
    dry_run: bool,
    reader: &mut (dyn BufRead + Send),
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let target = entity.display_target();
    let dry_run_message = if dry_run {
        let plan = api.plan_delete_property(entity, property_key).await?;
        format!(
            "Would delete property {} (id {}) on {} (DELETE {}).",
            terminal::line(&plan.property.key),
            terminal::line(&plan.property.id),
            terminal::line(&target),
            plan.path
        )
    } else {
        String::new()
    };
    let prompt = format!(
        "Delete property {} on {}? [y/N] ",
        terminal::line(property_key),
        terminal::line(&target)
    );
    let outcome = guard_destructive_with_io(
        &GuardOptions {
            prompt: &prompt,
            dry_run_message: &dry_run_message,
            force,
            dry_run,
        },
        reader,
        writer,
    )?;
    if outcome != GuardOutcome::Proceed {
        return Ok(());
    }
    let deleted = api.delete_property(entity, property_key).await?;
    safe_writeln!(
        writer,
        "Deleted property {} (id {}) on {}.",
        terminal::line(&deleted.key),
        terminal::line(&deleted.id),
        terminal::line(&target),
    )?;
    Ok(())
}

/// Formats a property list as a table.
fn properties_listing(page: &ConfluencePropertyListPage) -> Listing {
    let rows = page.results.iter().map(|prop| {
        let version = prop
            .version_number()
            .map_or_else(|| "-".to_string(), |v| v.to_string());
        vec![
            Cell::new(&prop.key),
            Cell::new(&prop.id),
            Cell::new(version),
        ]
    });
    let mut listing = Listing::new(
        Table::new([
            Column::new("KEY"),
            Column::new("ID"),
            Column::new("VERSION"),
        ])
        .rows(rows),
    )
    .empty_text("No properties found.");
    if page.has_more {
        listing = listing.note(
            "More properties exist; pass a higher --limit (or --limit 0 for all) to fetch more.",
        );
    }
    listing
}

/// Formats a single property as a table.
fn property_listing(prop: &ConfluenceProperty) -> Listing {
    let version = prop
        .version_number()
        .map_or_else(|| "-".to_string(), |v| v.to_string());
    let rendered = serde_json::to_string(&prop.value).unwrap_or_default();
    Listing::new(
        Table::new([
            Column::new("KEY"),
            Column::new("ID"),
            Column::new("VERSION"),
            Column::new("VALUE"),
        ])
        .rows([vec![
            Cell::new(&prop.key),
            Cell::new(&prop.id),
            Cell::new(version),
            Cell::new(rendered),
        ]]),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::io::Cursor;

    use serde_json::json;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::client::AtlassianClient;

    fn mock_api(base_url: &str) -> ConfluenceApi {
        let client = AtlassianClient::new(base_url, "user@example.com", "token").unwrap();
        ConfluenceApi::new(client)
    }

    fn prop_json(id: &str, key: &str, value: serde_json::Value, version: u64) -> serde_json::Value {
        json!({
            "id": id,
            "key": key,
            "value": value,
            "version": { "number": version }
        })
    }

    #[test]
    fn target_args_cover_all_entities_and_missing() {
        let empty = PropertyTargetArgs {
            page: None,
            blog: None,
            comment: None,
            space: None,
        };
        assert!(empty.to_entity().is_err());

        assert_eq!(
            PropertyTargetArgs {
                page: Some("100".into()),
                ..empty.clone()
            }
            .to_entity()
            .unwrap(),
            ConfluencePropertyEntity::Page("100".into())
        );
        assert_eq!(
            PropertyTargetArgs {
                blog: Some("200".into()),
                ..empty.clone()
            }
            .to_entity()
            .unwrap(),
            ConfluencePropertyEntity::Blog("200".into())
        );
        assert_eq!(
            PropertyTargetArgs {
                comment: Some("300".into()),
                ..empty.clone()
            }
            .to_entity()
            .unwrap(),
            ConfluencePropertyEntity::Comment("300".into())
        );
        assert_eq!(
            PropertyTargetArgs {
                space: Some("ENG".into()),
                ..empty
            }
            .to_entity()
            .unwrap(),
            ConfluencePropertyEntity::Space("ENG".into())
        );
    }

    #[test]
    fn read_json_value_handles_flag_file_stdin_and_errors() {
        let mut empty_stdin = Cursor::new(Vec::<u8>::new());
        assert_eq!(
            read_json_value(Some(r#"{"a":1}"#), None, &mut empty_stdin).unwrap(),
            json!({"a": 1})
        );
        assert!(read_json_value(Some("not-json"), None, &mut empty_stdin).is_err());
        assert!(read_json_value(None, None, &mut empty_stdin).is_err());

        let mut stdin = Cursor::new(b"\"from-stdin\"".to_vec());
        assert_eq!(
            read_json_value(None, Some("-"), &mut stdin).unwrap(),
            json!("from-stdin")
        );

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("val.json");
        std::fs::write(&file_path, "[1, 2, 3]").unwrap();
        assert_eq!(
            read_json_value(None, Some(file_path.to_str().unwrap()), &mut empty_stdin).unwrap(),
            json!([1, 2, 3])
        );
        let missing = dir.path().join("does-not-exist.json");
        assert!(read_json_value(None, Some(missing.to_str().unwrap()), &mut empty_stdin).is_err());
    }

    #[test]
    fn listings_format_properties_and_footer() {
        let empty = ConfluencePropertyListPage {
            results: vec![],
            has_more: false,
        };
        let _ = properties_listing(&empty);

        let page = ConfluencePropertyListPage {
            results: vec![ConfluenceProperty {
                id: "10".into(),
                key: "k1".into(),
                value: json!({"ok": true}),
                version: None,
            }],
            has_more: true,
        };
        let _ = properties_listing(&page);
        let _ = property_listing(&page.results[0]);
    }

    #[tokio::test]
    async fn run_list_get_set_and_delete_round_trip() {
        let server = MockServer::start().await;
        let api = mock_api(&server.uri());
        let page = ConfluencePropertyEntity::Page("100".into());

        // List + Get
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/100/properties"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [prop_json("11", "demo", json!({"v": 1}), 1)]
            })))
            .mount(&server)
            .await;

        run_list_properties(&api, &page, None, 50, &OutputFormat::Table)
            .await
            .unwrap();
        run_list_properties(&api, &page, Some("demo"), 50, &OutputFormat::Jsonl)
            .await
            .unwrap();
        run_get_property(&api, &page, "demo", &OutputFormat::Json)
            .await
            .unwrap();
        run_get_property(&api, &page, "demo", &OutputFormat::Jsonl)
            .await
            .unwrap();
        run_get_property(&api, &page, "demo", &OutputFormat::Table)
            .await
            .unwrap();

        // Set dry-run (existing key -> previews PUT with version 2)
        let mut buf = Vec::new();
        run_set_property(
            &api,
            &page,
            "demo",
            &json!({"v": 2}),
            Some("bump"),
            true,
            &mut buf,
        )
        .await
        .unwrap();
        let preview = String::from_utf8(buf).unwrap();
        assert!(preview.contains("Would PUT /wiki/api/v2/pages/100/properties/11"));
        assert!(preview.contains("\"number\": 2"));
        assert!(preview.contains("\"message\": \"bump\""));

        // Set real update
        Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/pages/100/properties/11"))
            .and(body_json(json!({
                "key": "demo",
                "value": {"v": 2},
                "version": {"number": 2}
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(prop_json(
                "11",
                "demo",
                json!({"v": 2}),
                2,
            )))
            .mount(&server)
            .await;

        let mut buf = Vec::new();
        run_set_property(&api, &page, "demo", &json!({"v": 2}), None, false, &mut buf)
            .await
            .unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("Updated property demo on page 100 (version 2)."));

        // Delete dry-run
        let mut reader = Cursor::new(Vec::<u8>::new());
        let mut writer = Vec::new();
        run_delete_property(&api, &page, "demo", false, true, &mut reader, &mut writer)
            .await
            .unwrap();
        let out = String::from_utf8(writer).unwrap();
        assert!(out.contains("Would delete property demo (id 11) on page 100"));

        // Delete declined at prompt
        let mut reader = Cursor::new(b"n\n".to_vec());
        let mut writer = Vec::new();
        run_delete_property(&api, &page, "demo", false, false, &mut reader, &mut writer)
            .await
            .unwrap();

        // Delete with --force
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/pages/100/properties/11"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let mut reader = Cursor::new(Vec::<u8>::new());
        let mut writer = Vec::new();
        run_delete_property(&api, &page, "demo", true, false, &mut reader, &mut writer)
            .await
            .unwrap();
        let out = String::from_utf8(writer).unwrap();
        assert!(out.contains("Deleted property demo (id 11) on page 100."));
    }

    #[tokio::test]
    async fn run_set_creates_when_key_missing() {
        let server = MockServer::start().await;
        let api = mock_api(&server.uri());
        let space = ConfluencePropertyEntity::Space("999".into());

        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/999/properties"))
            .and(query_param("key", "fresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/spaces/999/properties"))
            .and(body_json(json!({"key": "fresh", "value": "hi"})))
            .respond_with(ResponseTemplate::new(201).set_body_json(prop_json(
                "22",
                "fresh",
                json!("hi"),
                1,
            )))
            .mount(&server)
            .await;

        let mut buf = Vec::new();
        run_set_property(&api, &space, "fresh", &json!("hi"), None, false, &mut buf)
            .await
            .unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("Created property fresh on space 999 (version 1)."));
    }
}
