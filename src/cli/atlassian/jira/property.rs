//! CLI commands for JIRA entity properties (issues, projects, comments, users).

use std::io::{BufRead, Read, Write};

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_property::{JiraEntityProperty, JiraPropertyEntity, JiraPropertyKey};
use crate::cli::atlassian::format::{print_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_writeln};

/// Manages JIRA entity properties on issues, projects, comments and users.
#[derive(Parser)]
pub struct PropertyCommand {
    /// The property subcommand to execute.
    #[command(subcommand)]
    pub command: PropertySubcommands,
}

/// Entity property subcommands.
#[derive(Subcommand)]
pub enum PropertySubcommands {
    /// Lists property keys on a JIRA issue, project, comment or user (mirrors the `jira_property_list` MCP tool).
    ///
    /// Pass exactly one of `--issue`, `--project`, `--comment` or `--user` to
    /// choose the entity. `--user me` targets the authenticated user's account
    /// on Jira Cloud.
    List(ListCommand),
    /// Fetches a JIRA entity property value by key (mirrors the `jira_property_get` MCP tool).
    ///
    /// Outputs JSON by default (`{"key", "value"}`), or YAML, JSON Lines or a
    /// table via `-o`.
    Get(GetCommand),
    /// Creates or updates a JIRA entity property value (mirrors the `jira_property_set` MCP tool).
    ///
    /// Supply valid JSON with `--value <JSON>` or `--file <PATH>` (`-` reads
    /// standard input). Strings must be JSON-quoted (for example `"hello"`).
    /// `--dry-run` prints the would-be request without writing anything.
    Set(SetCommand),
    /// Deletes a JIRA entity property (mirrors the `jira_property_delete` MCP tool).
    ///
    /// Prompts for confirmation unless `--force` is passed. `--dry-run` prints
    /// the would-be request without deleting anything.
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

/// Identifies which JIRA entity a property belongs to.
#[derive(Debug, Clone, Args)]
#[group(required = true, multiple = false)]
pub struct EntityTargetArgs {
    /// Issue key or ID (e.g. `PROJ-123`). Also takes the issue's URL.
    #[arg(long, value_name = "KEY", value_parser = pasted_url::issue_key)]
    pub issue: Option<String>,

    /// Project key or ID (e.g. `PROJ`). Also takes the project's URL.
    #[arg(long, value_name = "KEY", value_parser = pasted_url::project_key)]
    pub project: Option<String>,

    /// Issue comment ID (e.g. `10001`).
    #[arg(long, value_name = "ID")]
    pub comment: Option<String>,

    /// User account ID, or `me` for the authenticated user (Jira Cloud only).
    #[arg(long, value_name = "USER")]
    pub user: Option<String>,
}

impl EntityTargetArgs {
    /// Converts the chosen flag into a [`JiraPropertyEntity`].
    pub(crate) fn to_entity(&self) -> Result<JiraPropertyEntity> {
        if let Some(issue) = &self.issue {
            return Ok(JiraPropertyEntity::Issue(issue.clone()));
        }
        if let Some(project) = &self.project {
            return Ok(JiraPropertyEntity::Project(project.clone()));
        }
        if let Some(comment) = &self.comment {
            return Ok(JiraPropertyEntity::Comment(comment.clone()));
        }
        if let Some(user) = &self.user {
            return Ok(JiraPropertyEntity::User(user.clone()));
        }
        bail!("Specify one of --issue, --project, --comment or --user")
    }
}

/// Lists entity property keys.
#[derive(Parser)]
pub struct ListCommand {
    /// Target entity.
    #[command(flatten)]
    pub target: EntityTargetArgs,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Fetches and displays property keys.
    pub async fn execute(self) -> Result<()> {
        let entity = self.target.to_entity()?;
        let (client, _instance_url) = create_client()?;
        run_list_properties(&client, &entity, &self.output).await
    }
}

/// Fetches a single entity property by key.
#[derive(Parser)]
pub struct GetCommand {
    /// Target entity.
    #[command(flatten)]
    pub target: EntityTargetArgs,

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
        run_get_property(&client, &entity, &self.property_key, &self.output).await
    }
}

/// Creates or updates an entity property.
#[derive(Parser)]
#[command(group(
    clap::ArgGroup::new("value_source")
        .required(true)
        .args(["value", "file"]),
))]
pub struct SetCommand {
    /// Target entity.
    #[command(flatten)]
    pub target: EntityTargetArgs,

    /// Property key to set.
    #[arg(value_name = "KEY")]
    pub property_key: String,

    /// JSON value to store (for example `{"enabled":true}` or `"text"`).
    #[arg(long, value_name = "JSON")]
    pub value: Option<String>,

    /// Read the JSON value from a file, or `-` for standard input.
    #[arg(long, value_name = "PATH")]
    pub file: Option<String>,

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
        let mut stdout = std::io::stdout();
        run_set_property(
            &client,
            &entity,
            &self.property_key,
            &value,
            self.dry_run,
            &mut stdout,
        )
        .await
    }
}

/// Deletes an entity property.
#[derive(Parser)]
pub struct DeleteCommand {
    /// Target entity.
    #[command(flatten)]
    pub target: EntityTargetArgs,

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
        let mut reader = std::io::BufReader::new(std::io::stdin());
        let mut writer = std::io::stdout();
        run_delete_property(
            &client,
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

/// Fetches and displays property keys on `entity`.
async fn run_list_properties(
    client: &AtlassianClient,
    entity: &JiraPropertyEntity,
    output: &OutputFormat,
) -> Result<()> {
    let keys = client.list_jira_entity_properties(entity).await?;
    print_listing(&keys, output, || keys_listing(&keys))
}

/// Fetches and displays one property on `entity`.
async fn run_get_property(
    client: &AtlassianClient,
    entity: &JiraPropertyEntity,
    property_key: &str,
    output: &OutputFormat,
) -> Result<()> {
    let prop = client
        .get_jira_entity_property(entity, property_key)
        .await?;
    print_listing(&prop, output, || property_listing(&prop))
}

/// Sets (or previews setting) a property on `entity`.
async fn run_set_property(
    client: &AtlassianClient,
    entity: &JiraPropertyEntity,
    property_key: &str,
    value: &serde_json::Value,
    dry_run: bool,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    if dry_run {
        let path = client
            .resolve_jira_property_path(entity, Some(property_key))
            .await?;
        let pretty =
            serde_json::to_string_pretty(value).context("Failed to format property value")?;
        safe_writeln!(out, "Would PUT {path}")?;
        safe_writeln!(out, "{pretty}")?;
        return Ok(());
    }
    let outcome = client
        .set_jira_entity_property(entity, property_key, value)
        .await?;
    safe_writeln!(
        out,
        "{} property {} on {}.",
        outcome.verb(),
        terminal::line(property_key),
        terminal::line(&entity.display_target()),
    )?;
    Ok(())
}

/// Deletes (or previews deleting) a property on `entity` with confirmation guard.
async fn run_delete_property(
    client: &AtlassianClient,
    entity: &JiraPropertyEntity,
    property_key: &str,
    force: bool,
    dry_run: bool,
    reader: &mut (dyn BufRead + Send),
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let target = entity.display_target();
    let dry_run_message = if dry_run {
        let path = client
            .resolve_jira_property_path(entity, Some(property_key))
            .await?;
        let existing = client
            .get_jira_entity_property(entity, property_key)
            .await?;
        format!(
            "Would delete property {} on {} (DELETE {path}).",
            terminal::line(&existing.key),
            terminal::line(&target)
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
    client
        .delete_jira_entity_property(entity, property_key)
        .await?;
    safe_writeln!(
        writer,
        "Deleted property {} on {}.",
        terminal::line(property_key),
        terminal::line(&target),
    )?;
    Ok(())
}

/// Formats a property key list as a table.
fn keys_listing(keys: &[JiraPropertyKey]) -> Listing {
    let rows = keys.iter().map(|entry| vec![Cell::new(&entry.key)]);
    Listing::new(Table::new([Column::new("KEY")]).rows(rows)).empty_text("No properties found.")
}

/// Formats a single property as a two-column table.
fn property_listing(prop: &JiraEntityProperty) -> Listing {
    let rendered = serde_json::to_string(&prop.value).unwrap_or_default();
    Listing::new(
        Table::new([Column::new("KEY"), Column::new("VALUE")])
            .rows([vec![Cell::new(&prop.key), Cell::new(rendered)]]),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@example.com", "token").unwrap()
    }

    #[test]
    fn target_args_cover_all_entities_and_missing() {
        let empty = EntityTargetArgs {
            issue: None,
            project: None,
            comment: None,
            user: None,
        };
        assert!(empty.to_entity().is_err());

        assert_eq!(
            EntityTargetArgs {
                issue: Some("PROJ-1".into()),
                ..empty.clone()
            }
            .to_entity()
            .unwrap(),
            JiraPropertyEntity::Issue("PROJ-1".into())
        );
        assert_eq!(
            EntityTargetArgs {
                project: Some("PROJ".into()),
                ..empty.clone()
            }
            .to_entity()
            .unwrap(),
            JiraPropertyEntity::Project("PROJ".into())
        );
        assert_eq!(
            EntityTargetArgs {
                comment: Some("10001".into()),
                ..empty.clone()
            }
            .to_entity()
            .unwrap(),
            JiraPropertyEntity::Comment("10001".into())
        );
        assert_eq!(
            EntityTargetArgs {
                user: Some("me".into()),
                ..empty
            }
            .to_entity()
            .unwrap(),
            JiraPropertyEntity::User("me".into())
        );
    }

    #[test]
    fn read_json_value_from_flag_file_stdin_and_errors() {
        let mut empty_stdin = Cursor::new(Vec::<u8>::new());
        assert_eq!(
            read_json_value(Some(r#"{"a":1}"#), None, &mut empty_stdin).unwrap(),
            serde_json::json!({"a": 1})
        );

        let mut stdin = Cursor::new(b"[1, 2]".to_vec());
        assert_eq!(
            read_json_value(None, Some("-"), &mut stdin).unwrap(),
            serde_json::json!([1, 2])
        );

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("val.json");
        std::fs::write(&file, r#""hello""#).unwrap();
        assert_eq!(
            read_json_value(None, Some(file.to_str().unwrap()), &mut empty_stdin).unwrap(),
            serde_json::json!("hello")
        );

        assert!(read_json_value(Some("not-json"), None, &mut empty_stdin).is_err());
        assert!(read_json_value(None, None, &mut empty_stdin).is_err());
        assert!(read_json_value(
            None,
            Some(dir.path().join("missing.json").to_str().unwrap()),
            &mut empty_stdin
        )
        .is_err());
    }

    #[test]
    fn listings_format_keys_and_property() {
        use crate::cli::atlassian::format::Columnar;

        let empty = keys_listing(&[]);
        assert_eq!(
            empty.rendered(Columnar::Table).0.trim(),
            "No properties found."
        );

        let keys = keys_listing(&[JiraPropertyKey {
            key: "app.flag".into(),
            self_url: None,
        }]);
        assert!(keys.rendered(Columnar::Table).0.contains("app.flag"));

        let prop = property_listing(&JiraEntityProperty {
            key: "app.flag".into(),
            value: serde_json::json!({"on": true}),
        });
        let (rendered, _) = prop.rendered(Columnar::Table);
        assert!(rendered.contains("app.flag"));
        assert!(rendered.contains("{\"on\":true}"));
    }

    #[tokio::test]
    async fn run_list_and_get_succeed() {
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        let entity = JiraPropertyEntity::Issue("PROJ-1".into());

        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/properties"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"keys": [{"key": "k1"}]})),
            )
            .mount(&server)
            .await;
        run_list_properties(&client, &entity, &OutputFormat::Table)
            .await
            .unwrap();
        run_list_properties(&client, &entity, &OutputFormat::Json)
            .await
            .unwrap();

        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/properties/k1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "k1", "value": true})),
            )
            .mount(&server)
            .await;
        run_get_property(&client, &entity, "k1", &OutputFormat::Json)
            .await
            .unwrap();
        run_get_property(&client, &entity, "k1", &OutputFormat::Table)
            .await
            .unwrap();
        run_get_property(&client, &entity, "k1", &OutputFormat::Jsonl)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_set_dry_run_and_write() {
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        let entity = JiraPropertyEntity::Project("PROJ".into());

        let mut out = Vec::new();
        run_set_property(
            &client,
            &entity,
            "cfg",
            &serde_json::json!({"v": 1}),
            true,
            &mut out,
        )
        .await
        .unwrap();
        let preview = String::from_utf8(out).unwrap();
        assert!(preview.contains("Would PUT /rest/api/3/project/PROJ/properties/cfg"));
        assert!(preview.contains("\"v\": 1"));

        Mock::given(method("PUT"))
            .and(path("/rest/api/3/project/PROJ/properties/cfg"))
            .and(body_json(serde_json::json!({"v": 1})))
            .respond_with(ResponseTemplate::new(201))
            .expect(1)
            .mount(&server)
            .await;
        let mut out = Vec::new();
        run_set_property(
            &client,
            &entity,
            "cfg",
            &serde_json::json!({"v": 1}),
            false,
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Created property cfg on project PROJ.\n"
        );
    }

    #[tokio::test]
    async fn run_delete_dry_run_cancel_and_force() {
        let server = MockServer::start().await;
        let client = mock_client(&server.uri());
        let entity = JiraPropertyEntity::Comment("10001".into());

        // Dry run reads the property and sends no DELETE.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/comment/10001/properties/tag"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "tag", "value": "ok"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let mut reader = Cursor::new(b"".to_vec());
        let mut writer = Vec::new();
        run_delete_property(
            &client,
            &entity,
            "tag",
            false,
            true,
            &mut reader,
            &mut writer,
        )
        .await
        .unwrap();
        let text = String::from_utf8(writer).unwrap();
        assert!(text.contains("Would delete property tag on comment 10001"));
        assert!(text.contains("DELETE /rest/api/3/comment/10001/properties/tag"));

        // Declining prompt cancels without calling DELETE.
        let mut reader = Cursor::new(b"n\n".to_vec());
        let mut writer = Vec::new();
        run_delete_property(
            &client,
            &entity,
            "tag",
            false,
            false,
            &mut reader,
            &mut writer,
        )
        .await
        .unwrap();
        assert!(String::from_utf8(writer).unwrap().contains("Cancelled."));

        // --force proceeds and deletes.
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/comment/10001/properties/tag"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let mut reader = Cursor::new(b"".to_vec());
        let mut writer = Vec::new();
        run_delete_property(
            &client,
            &entity,
            "tag",
            true,
            false,
            &mut reader,
            &mut writer,
        )
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(writer).unwrap(),
            "Deleted property tag on comment 10001.\n"
        );
    }
}
