//! CLI commands for Confluence folders: create, get, delete and restore.
//!
//! A folder holds pages and other folders. Deleting one moves only the folder
//! to the trash: Confluence moves its pages and folders up to its parent.
//! Restoring it brings back the folder alone, under the space's home page.

use std::io::{self, BufRead, Write};

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::confluence_types::{ConfluenceFolder, NewFolder};
use crate::cli::atlassian::format::{write_listing, Cell, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_writeln};

/// Creates, reads, deletes and restores Confluence folders.
#[derive(Parser)]
pub struct FolderCommand {
    /// The folder subcommand to execute.
    #[command(subcommand)]
    pub command: FolderSubcommands,
}

/// Folder subcommands.
#[derive(Subcommand)]
pub enum FolderSubcommands {
    /// Creates a folder and prints its ID (mirrors the `confluence_folder_create` MCP tool).
    ///
    /// Without `--parent`, Confluence puts the folder under the space's home
    /// page. A folder can hold pages (`confluence create --parent`,
    /// `confluence move --target`) and other folders.
    Create(CreateFolderCommand),
    /// Shows a folder: its title, status, space, parent and ancestors (mirrors the `confluence_folder_get` MCP tool).
    Get(GetFolderCommand),
    /// Moves a folder to the trash (mirrors the `confluence_folder_delete` MCP tool).
    ///
    /// Only the folder is deleted: Confluence moves its pages and folders up
    /// to its parent. A folder already in the trash is refused, as jiraiya
    /// does not purge folders.
    Delete(DeleteFolderCommand),
    /// Restores a folder from the trash (mirrors the `confluence_folder_restore` MCP tool).
    ///
    /// Confluence puts the folder back under the space's home page, not
    /// under its former parent, and empty: the pages and folders that moved
    /// up when it was deleted stay where they are. A folder whose title
    /// another current folder of the space has taken since is refused, as
    /// Confluence would restore it and leave two folders with one title.
    Restore(RestoreFolderCommand),
}

impl FolderCommand {
    /// Executes the folder command.
    pub async fn execute(self) -> Result<()> {
        let (client, instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = crate::cli::confirm::stdin_reader();
        let mut writer = io::stdout();
        match self.command {
            FolderSubcommands::Create(cmd) => cmd.run(&api, &mut writer).await,
            FolderSubcommands::Get(cmd) => cmd.run(&api, &mut writer).await,
            FolderSubcommands::Delete(cmd) => {
                cmd.run(&api, &instance_url, &mut reader, &mut writer).await
            }
            FolderSubcommands::Restore(cmd) => {
                cmd.run(&api, &instance_url, &mut reader, &mut writer).await
            }
        }
    }
}

/// Creates a Confluence folder.
#[derive(Parser)]
pub struct CreateFolderCommand {
    /// Space key (e.g., "ENG"). Also takes a URL in the space.
    #[arg(long, value_parser = pasted_url::space_key)]
    pub space: String,

    /// Folder title. Must not be blank, nor held by another folder of the
    /// space (ignoring case), as Confluence refuses that.
    #[arg(long)]
    pub title: String,

    /// ID of the page or folder to create the folder under (e.g., 12345678). Also takes its URL.
    #[arg(long, value_parser = pasted_url::page_id)]
    pub parent: Option<String>,

    /// Shows what would be sent without creating. Makes the create's checks:
    /// reads the space, the folders that may hold the title, and the parent.
    #[arg(long)]
    pub dry_run: bool,
}

impl CreateFolderCommand {
    /// Creates the folder, or with `--dry-run` shows the request.
    async fn run(self, api: &ConfluenceApi, writer: &mut (dyn Write + Send)) -> Result<()> {
        let new = api
            .check_new_folder(&self.space, &self.title, self.parent.as_deref())
            .await?;
        if self.dry_run {
            return write_create_dry_run(&new, writer);
        }
        let folder = api.create_folder(&new).await?;
        safe_writeln!(writer, "{}", folder.id)?;
        Ok(())
    }
}

/// Writes what a folder create would send.
fn write_create_dry_run(new: &NewFolder, writer: &mut (dyn Write + Send)) -> Result<()> {
    let parent = match &new.parent_id {
        Some(parent) => format!("  Parent ID:  {parent}"),
        None => "  Parent:     the space's home page".to_string(),
    };
    let body = terminal::json(&serde_json::to_string_pretty(&new.body())?);
    let lines = [
        "Dry run — would create folder:".to_string(),
        format!("  Space:      {} (ID {})", new.space_key, new.space_id),
        format!("  Title:      {}", terminal::line(&new.title)),
        parent,
        String::new(),
        format!("POST {}", NewFolder::PATH),
        body,
    ];
    safe_writeln!(writer, "{}", lines.join("\n"))?;
    Ok(())
}

/// Shows a Confluence folder.
#[derive(Parser)]
pub struct GetFolderCommand {
    /// Folder ID (e.g., 12345678). Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub id: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl GetFolderCommand {
    /// Reads the folder and writes it in the chosen format.
    async fn run(self, api: &ConfluenceApi, writer: &mut (dyn Write + Send)) -> Result<()> {
        let folder = api.get_folder(&self.id).await?;
        write_listing(&folder, &self.output, writer, || folder_listing(&folder))
    }
}

/// A folder as a two-column table of its fields.
fn folder_listing(folder: &ConfluenceFolder) -> Listing {
    let space = match &folder.space_key {
        Some(key) => format!("{key} (ID {})", folder.space_id),
        None => folder.space_id.clone(),
    };
    let ancestors = (!folder.ancestors.is_empty()).then(|| {
        folder
            .ancestors
            .iter()
            .map(|a| format!("{} {}", a.content_type, a.id))
            .collect::<Vec<_>>()
            .join(" > ")
    });
    let rows = [
        ("ID", Cell::new(&folder.id)),
        ("TITLE", Cell::new(&folder.title)),
        ("STATUS", Cell::new(&folder.status)),
        ("SPACE", Cell::new(space)),
        ("PARENT", Cell::optional(folder.parent())),
        ("ANCESTORS", Cell::optional(ancestors)),
        ("URL", Cell::optional(folder.url.as_deref())),
    ];
    Listing::new(Table::fields(rows))
}

/// Moves a Confluence folder to the trash.
#[derive(Parser)]
pub struct DeleteFolderCommand {
    /// Folder ID (e.g., 12345678). Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub id: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what the delete would do without doing it. Reads the folder to
    /// name it and check its status.
    #[arg(long)]
    pub dry_run: bool,
}

impl DeleteFolderCommand {
    /// Asks first (unless `--force`), then moves the folder to the trash.
    async fn run(
        self,
        api: &ConfluenceApi,
        instance_url: &str,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let id = &self.id;
        if !self.force || self.dry_run {
            let folder = api.plan_folder_delete(id).await.map_err(|e| {
                if self.dry_run {
                    e.context(format!("Deleting folder {id} would be refused"))
                } else {
                    e
                }
            })?;
            let title = terminal::line(&folder.title);
            let to = terminal::line(&folder.children_destination());
            let outcome = guard_destructive_with_io(
                &GuardOptions {
                    prompt: &format!(
                        "Move folder {id} ({title}) to the trash? Its pages and folders are not \
                         deleted: they move up to {to}. [y/N] "
                    ),
                    dry_run_message: &format!(
                        "Would move folder {id} ({title}) to the trash. Its pages and folders \
                         would move up to {to}, not be deleted."
                    ),
                    force: self.force,
                    dry_run: self.dry_run,
                },
                reader,
                writer,
            )?;
            if outcome != GuardOutcome::Proceed {
                return Ok(());
            }
        }

        // The folder is read again just before the delete, so one trashed
        // while the question waited is not sent a second delete.
        let folder = api.delete_folder(id).await?;
        let to = folder.children_destination();
        let title = terminal::line(&folder.title);
        let message = format!(
            "Moved folder {id} ({title}) to the trash on {instance_url}. Its pages and folders \
             moved up to {to}."
        );
        safe_writeln!(writer, "{message}")?;
        Ok(())
    }
}

/// Restores a Confluence folder from the trash.
#[derive(Parser)]
pub struct RestoreFolderCommand {
    /// Folder ID (e.g., 12345678). Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub id: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Shows what would be sent without restoring. Makes the restore's
    /// checks: reads the folder and the folders that may hold its title.
    #[arg(long)]
    pub dry_run: bool,
}

/// What a folder restore leaves where it was.
const RESTORE_LEAVES: &str = "Its former pages and folders stay where they moved when it was \
                              deleted.";

impl RestoreFolderCommand {
    /// Asks first (unless `--force`), then restores the folder.
    async fn run(
        self,
        api: &ConfluenceApi,
        instance_url: &str,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let id = &self.id;
        if !self.force || self.dry_run {
            let restore = api.plan_folder_restore(id).await.map_err(|e| {
                if self.dry_run {
                    e.context(format!("Restoring folder {id} would be refused"))
                } else {
                    e
                }
            })?;
            let title = terminal::line(&restore.folder.title);
            let body = terminal::json(&serde_json::to_string_pretty(&restore.body())?);
            let outcome = guard_destructive_with_io(
                &GuardOptions {
                    prompt: &format!(
                        "Restore folder {id} ({title}) from the trash? Confluence puts it under \
                         the space's home page. {RESTORE_LEAVES} [y/N] "
                    ),
                    dry_run_message: &format!(
                        "Would restore folder {id} ({title}) from the trash, under the space's \
                         home page. {RESTORE_LEAVES}\n\nPUT {}\n{body}",
                        restore.path()
                    ),
                    force: self.force,
                    dry_run: self.dry_run,
                },
                reader,
                writer,
            )?;
            if outcome != GuardOutcome::Proceed {
                return Ok(());
            }
        }

        // The folder is read again just before the restore, so one restored
        // while the question waited is not sent a second request.
        let folder = api.restore_folder(id).await?;
        let message = format!(
            "Restored folder {id} ({}) from the trash on {instance_url}. It is under {}. \
             {RESTORE_LEAVES}",
            terminal::line(&folder.title),
            folder.location()
        );
        safe_writeln!(writer, "{message}")?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use crate::atlassian::confluence_types::FolderAncestor;
    use crate::test_support::{
        folder_json, mount_folder, mount_folder_restore, mount_folder_space, mount_folder_titles,
        mount_home_page, mount_parent, put_bodies, Answer, HOME_PAGE_CHILDREN,
    };
    use std::io::Cursor;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap())
    }

    fn create_command(parent: Option<&str>, dry_run: bool) -> CreateFolderCommand {
        CreateFolderCommand {
            space: "ENG".to_string(),
            title: "Plans".to_string(),
            parent: parent.map(String::from),
            dry_run,
        }
    }

    /// The `POST`s the server received.
    async fn posts(server: &MockServer) -> usize {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "POST")
            .count()
    }

    #[tokio::test]
    async fn create_prints_the_new_folders_id() {
        let server = MockServer::start().await;
        mount_folder_space(&server).await;
        mount_parent(&server, "100", "current", 98765, "ENG").await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/folders"))
            .and(body_json(
                serde_json::json!({"spaceId": "98765", "title": "Plans", "parentId": "100"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(folder_json("555", "current")))
            .expect(1)
            .mount(&server)
            .await;

        let mut out = Vec::new();
        create_command(Some("100"), false)
            .run(&api(&server), &mut out)
            .await
            .unwrap();

        assert_eq!(String::from_utf8(out).unwrap(), "555\n");
    }

    #[tokio::test]
    async fn create_dry_run_shows_the_request_and_sends_nothing() {
        for (parent, expected) in [
            (Some("100"), "  Parent ID:  100\n"),
            (None, "  Parent:     the space's home page\n"),
        ] {
            let server = MockServer::start().await;
            mount_folder_space(&server).await;
            mount_parent(&server, "100", "current", 98765, "ENG").await;

            let mut out = Vec::new();
            create_command(parent, true)
                .run(&api(&server), &mut out)
                .await
                .unwrap();

            let out = String::from_utf8(out).unwrap();
            assert!(out.starts_with("Dry run — would create folder:\n"), "{out}");
            assert!(out.contains("  Space:      ENG (ID 98765)\n"), "{out}");
            assert!(out.contains("  Title:      Plans\n"), "{out}");
            assert!(out.contains(expected), "{out}");
            assert!(out.contains("POST /wiki/api/v2/folders\n"), "{out}");
            assert!(out.contains("\"spaceId\": \"98765\""), "{out}");
            assert_eq!(posts(&server).await, 0);
        }
    }

    #[tokio::test]
    async fn create_dry_run_refuses_a_title_another_folder_holds() {
        let server = MockServer::start().await;
        mount_folder_space(&server).await;
        mount_folder_titles(
            &server,
            serde_json::json!([{"id": "777", "type": "folder", "title": "PLANS", "status": "current"}]),
        )
        .await;

        let mut out = Vec::new();
        let err = create_command(None, true)
            .run(&api(&server), &mut out)
            .await
            .unwrap_err();

        assert!(
            err.to_string().starts_with(
                "Folder title \"Plans\" is taken in space ENG: folder 777 is titled \"PLANS\""
            ),
            "{err}"
        );
        assert!(out.is_empty());
        assert_eq!(posts(&server).await, 0);
    }

    #[tokio::test]
    async fn create_dry_run_fails_where_the_create_would() {
        let server = MockServer::start().await;
        mount_folder_space(&server).await;
        mount_parent(&server, "100", "trashed", 98765, "ENG").await;

        let mut out = Vec::new();
        let err = create_command(Some("100"), true)
            .run(&api(&server), &mut out)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("is trashed"), "{err}");
        assert!(out.is_empty());
    }

    fn get_command(output: OutputFormat) -> GetFolderCommand {
        GetFolderCommand {
            id: "555".to_string(),
            output,
        }
    }

    #[tokio::test]
    async fn get_writes_a_table_of_the_folder() {
        let server = MockServer::start().await;
        mount_folder(&server, "555", "current").await;

        let mut out = Vec::new();
        get_command(OutputFormat::Table)
            .run(&api(&server), &mut out)
            .await
            .unwrap();

        let out = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "FIELD      VALUE");
        assert!(lines.contains(&"ID         555"), "{out}");
        assert!(lines.contains(&"TITLE      Plans"), "{out}");
        assert!(lines.contains(&"STATUS     current"), "{out}");
        assert!(lines.contains(&"SPACE      ENG (ID 98765)"), "{out}");
        assert!(lines.contains(&"PARENT     page 100"), "{out}");
        assert!(lines.contains(&"ANCESTORS  page 100"), "{out}");
        assert!(
            out.contains(&format!(
                "URL        {}/wiki/spaces/ENG/folder/555",
                server.uri()
            )),
            "{out}"
        );
    }

    #[tokio::test]
    async fn get_writes_yaml() {
        let server = MockServer::start().await;
        mount_folder(&server, "555", "current").await;

        let mut out = Vec::new();
        get_command(OutputFormat::Yaml)
            .run(&api(&server), &mut out)
            .await
            .unwrap();

        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("id: '555'"), "{out}");
        assert!(out.contains("space_key: ENG"), "{out}");
        assert!(
            out.contains("ancestors:\n- id: '100'\n  type: page"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn get_writes_jsonl_as_one_line() {
        let server = MockServer::start().await;
        mount_folder(&server, "555", "current").await;

        let mut out = Vec::new();
        get_command(OutputFormat::Jsonl)
            .run(&api(&server), &mut out)
            .await
            .unwrap();

        let out = String::from_utf8(out).unwrap();
        assert_eq!(out.lines().count(), 1, "{out}");
        let line: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(line["id"], "555");
        assert_eq!(line["ancestors"][0]["type"], "page");
    }

    /// Runs each subcommand through `execute`, the credential entry point,
    /// against a mock site: a create, a delete and a restore as dry runs, so
    /// nothing reads standard input, and a get.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn execute_dispatches_each_subcommand() {
        use crate::atlassian::auth::{
            ATLASSIAN_API_TOKEN, ATLASSIAN_EMAIL, ATLASSIAN_INSTANCE_URL,
        };

        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let server = MockServer::start().await;
        mount_folder(&server, "555", "current").await;
        mount_folder_restore(&server, "556", u64::MAX).await;
        std::env::set_var(ATLASSIAN_INSTANCE_URL, server.uri());
        std::env::set_var(ATLASSIAN_EMAIL, "user@test.com");
        crate::test_support::redirect_home();
        std::env::set_var(ATLASSIAN_API_TOKEN, "fake-token");

        let mut results = Vec::new();
        for command in [
            FolderSubcommands::Create(create_command(None, true)),
            FolderSubcommands::Get(get_command(OutputFormat::Json)),
            FolderSubcommands::Delete(delete_command(false, true)),
            FolderSubcommands::Restore(RestoreFolderCommand {
                id: "556".to_string(),
                force: false,
                dry_run: true,
            }),
        ] {
            results.push(FolderCommand { command }.execute().await);
        }

        std::env::remove_var(ATLASSIAN_INSTANCE_URL);
        std::env::remove_var(ATLASSIAN_EMAIL);
        crate::test_support::restore_home();
        std::env::remove_var(ATLASSIAN_API_TOKEN);
        for result in results {
            result.unwrap();
        }
        assert_eq!(posts(&server).await, 0);
        assert!(put_bodies(&server).await.is_empty());
    }

    #[test]
    fn a_folder_table_marks_what_is_missing() {
        let folder = ConfluenceFolder {
            id: "555".to_string(),
            title: "Plans".to_string(),
            status: "trashed".to_string(),
            space_key: None,
            space_id: "98765".to_string(),
            parent_id: None,
            parent_type: None,
            ancestors: Vec::new(),
            url: None,
        };
        let table = folder_listing(&folder).table_view();
        assert!(table.contains("SPACE      98765\n"), "{table}");
        assert!(table.contains("PARENT     -\n"), "{table}");
        assert!(table.contains("ANCESTORS  -\n"), "{table}");
        assert!(table.contains("URL        -\n"), "{table}");
        assert_eq!(folder.children_destination(), "the top level of the space");

        let nested = ConfluenceFolder {
            parent_id: Some("200".to_string()),
            ancestors: vec![
                FolderAncestor {
                    id: "100".to_string(),
                    content_type: "page".to_string(),
                },
                FolderAncestor {
                    id: "200".to_string(),
                    content_type: "folder".to_string(),
                },
            ],
            ..folder
        };
        let table = folder_listing(&nested).table_view();
        assert!(table.contains("PARENT     200\n"), "{table}");
        assert!(
            table.contains("ANCESTORS  page 100 > folder 200\n"),
            "{table}"
        );
        assert_eq!(nested.children_destination(), "200");
        assert_eq!(
            folder_listing(&nested).csv_view(),
            "FIELD,VALUE\r\nID,555\r\nTITLE,Plans\r\nSTATUS,trashed\r\nSPACE,98765\r\n\
             PARENT,200\r\nANCESTORS,page 100 > folder 200\r\nURL,\r\n"
        );
    }

    fn delete_command(force: bool, dry_run: bool) -> DeleteFolderCommand {
        DeleteFolderCommand {
            id: "555".to_string(),
            force,
            dry_run,
        }
    }

    /// Runs `command` against a site holding folder 555 in `status`, with
    /// `input` on standard input; returns its result, its output and the
    /// number of deletes sent.
    async fn run_delete(
        command: DeleteFolderCommand,
        status: &str,
        input: &[u8],
    ) -> (Result<()>, String, usize) {
        let server = MockServer::start().await;
        mount_folder(&server, "555", status).await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/folders/555"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let mut reader = Cursor::new(input.to_vec());
        let mut out = Vec::new();
        let result = command
            .run(
                &api(&server),
                "https://example.atlassian.net",
                &mut reader,
                &mut out,
            )
            .await;
        let deletes = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "DELETE")
            .count();
        (result, String::from_utf8(out).unwrap(), deletes)
    }

    #[tokio::test]
    async fn delete_asks_says_where_the_children_go_and_trashes_on_yes() {
        let (result, out, deletes) =
            run_delete(delete_command(false, false), "current", b"y\n").await;

        result.unwrap();
        assert!(
            out.contains(
                "Move folder 555 (Plans) to the trash? Its pages and folders are not deleted: \
                 they move up to page 100. [y/N] "
            ),
            "{out}"
        );
        assert!(
            out.contains(
                "Moved folder 555 (Plans) to the trash on https://example.atlassian.net. Its \
                 pages and folders moved up to page 100."
            ),
            "{out}"
        );
        assert_eq!(deletes, 1);
    }

    #[tokio::test]
    async fn delete_answered_no_deletes_nothing() {
        let (result, out, deletes) =
            run_delete(delete_command(false, false), "current", b"n\n").await;

        result.unwrap();
        assert!(!out.contains("Moved folder"), "{out}");
        assert_eq!(deletes, 0);
    }

    #[tokio::test]
    async fn delete_with_force_does_not_ask() {
        let (result, out, deletes) = run_delete(delete_command(true, false), "current", b"").await;

        result.unwrap();
        assert!(!out.contains("[y/N]"), "{out}");
        assert!(out.starts_with("Moved folder 555 (Plans)"), "{out}");
        assert_eq!(deletes, 1);
    }

    #[tokio::test]
    async fn delete_dry_run_says_what_it_would_do() {
        for force in [false, true] {
            let (result, out, deletes) =
                run_delete(delete_command(force, true), "current", b"").await;

            result.unwrap();
            assert!(
                out.contains(
                    "Would move folder 555 (Plans) to the trash. Its pages and folders would \
                     move up to page 100, not be deleted."
                ),
                "{out}"
            );
            assert_eq!(deletes, 0);
        }
    }

    #[tokio::test]
    async fn delete_of_a_trashed_folder_is_refused_and_its_dry_run_says_so() {
        for (dry_run, force) in [(true, false), (false, false), (false, true)] {
            let (result, _, deletes) =
                run_delete(delete_command(force, dry_run), "trashed", b"y\n").await;

            let err = format!("{:#}", result.unwrap_err());
            assert!(err.contains("already in the trash"), "{err}");
            assert_eq!(
                err.contains("Deleting folder 555 would be refused"),
                dry_run,
                "{err}"
            );
            assert_eq!(deletes, 0);
        }
    }

    fn restore_command(force: bool, dry_run: bool) -> RestoreFolderCommand {
        RestoreFolderCommand {
            id: "555".to_string(),
            force,
            dry_run,
        }
    }

    /// Runs `command` against `server` with `input` on standard input;
    /// returns its result, its output and the restores sent.
    async fn run_restore_on(
        server: &MockServer,
        command: RestoreFolderCommand,
        input: &[u8],
    ) -> (Result<()>, String, usize) {
        let mut reader = Cursor::new(input.to_vec());
        let mut out = Vec::new();
        let result = command
            .run(
                &api(server),
                "https://example.atlassian.net",
                &mut reader,
                &mut out,
            )
            .await;
        let restores = put_bodies(server).await.len();
        (result, String::from_utf8(out).unwrap(), restores)
    }

    /// [`run_restore_on`] a site where folder 555 is in the trash and can be
    /// restored.
    async fn run_restore(
        command: RestoreFolderCommand,
        input: &[u8],
    ) -> (Result<()>, String, usize) {
        let server = MockServer::start().await;
        mount_folder_restore(&server, "555", 2).await;
        run_restore_on(&server, command, input).await
    }

    #[tokio::test]
    async fn restore_asks_says_what_stays_and_restores_on_yes() {
        let (result, out, restores) = run_restore(restore_command(false, false), b"y\n").await;

        result.unwrap();
        assert!(
            out.contains(
                "Restore folder 555 (Plans) from the trash? Confluence puts it under the space's \
                 home page. Its former pages and folders stay where they moved when it was \
                 deleted. [y/N] "
            ),
            "{out}"
        );
        assert!(
            out.ends_with(
                "Restored folder 555 (Plans) from the trash on https://example.atlassian.net. It \
                 is under page 200. Its former pages and folders stay where they moved when it \
                 was deleted.\n"
            ),
            "{out}"
        );
        assert_eq!(restores, 1);
    }

    #[tokio::test]
    async fn a_title_taken_while_the_prompt_waits_is_not_restored_onto() {
        let server = MockServer::start().await;
        mount_folder_restore(&server, "555", 2).await;
        mount_home_page(&server, serde_json::json!([])).await;
        // Folder 777 is created while the question waits, too new for the
        // search (rust-works/jiraiya#699).
        let holder = serde_json::json!(
            {"id": "777", "type": "folder", "title": "Plans", "status": "current"}
        );
        let asked = Arc::new(AtomicBool::new(false));
        let created = Arc::clone(&asked);
        Mock::given(method("GET"))
            .and(move |_: &wiremock::Request| created.load(Ordering::SeqCst))
            .and(path(HOME_PAGE_CHILDREN))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [holder.clone()]})),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/folders/777"))
            .respond_with(ResponseTemplate::new(200).set_body_json(holder))
            .mount(&server)
            .await;

        let mut reader = Answer::reader("y\n", &asked);
        let mut out = Vec::new();
        let result = restore_command(false, false)
            .run(
                &api(&server),
                "https://example.atlassian.net",
                &mut reader,
                &mut out,
            )
            .await;

        let err = result.unwrap_err().to_string();
        assert!(err.contains("folder 777 is titled \"Plans\""), "{err}");
        assert!(String::from_utf8(out).unwrap().contains("[y/N]"));
        assert!(put_bodies(&server).await.is_empty());
    }

    #[tokio::test]
    async fn restore_answered_no_restores_nothing() {
        let (result, out, restores) = run_restore(restore_command(false, false), b"n\n").await;

        result.unwrap();
        assert!(!out.contains("Restored folder"), "{out}");
        assert_eq!(restores, 0);
    }

    #[tokio::test]
    async fn restore_with_force_does_not_ask() {
        let server = MockServer::start().await;
        mount_folder_restore(&server, "555", 1).await;
        let (result, out, restores) =
            run_restore_on(&server, restore_command(true, false), b"").await;

        result.unwrap();
        assert!(out.starts_with("Restored folder 555 (Plans)"), "{out}");
        assert_eq!(restores, 1);
    }

    #[tokio::test]
    async fn restore_dry_run_shows_the_request() {
        for force in [false, true] {
            let (result, out, restores) = run_restore(restore_command(force, true), b"").await;

            result.unwrap();
            assert!(
                out.starts_with(
                    "Would restore folder 555 (Plans) from the trash, under the space's home \
                     page. Its former pages and folders stay where they moved when it was \
                     deleted.\n\nPUT /wiki/rest/api/content/555\n{\n"
                ),
                "{out}"
            );
            assert!(out.contains("\"status\": \"current\""), "{out}");
            assert_eq!(restores, 0);
        }
    }

    #[tokio::test]
    async fn restore_of_a_current_folder_is_refused_and_its_dry_run_says_so() {
        for (dry_run, force) in [(true, false), (false, false), (false, true)] {
            let server = MockServer::start().await;
            mount_folder(&server, "555", "current").await;
            let (result, _, restores) =
                run_restore_on(&server, restore_command(force, dry_run), b"y\n").await;

            let err = format!("{:#}", result.unwrap_err());
            assert!(err.contains("is current, not in the trash"), "{err}");
            assert_eq!(
                err.contains("Restoring folder 555 would be refused"),
                dry_run,
                "{err}"
            );
            assert_eq!(restores, 0);
        }
    }

    #[test]
    fn folder_subcommands_parse() {
        use clap::Parser;

        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            folder: FolderSubcommands,
        }

        let create = Cli::try_parse_from([
            "x",
            "create",
            "--space",
            "ENG",
            "--title",
            "Plans",
            "--parent",
            "100",
            "--dry-run",
        ])
        .unwrap();
        assert!(matches!(
            create.folder,
            FolderSubcommands::Create(CreateFolderCommand { dry_run: true, .. })
        ));
        let get = Cli::try_parse_from(["x", "get", "555", "-o", "json"]).unwrap();
        assert!(matches!(get.folder, FolderSubcommands::Get(_)));
        let delete = Cli::try_parse_from(["x", "delete", "555", "--force"]).unwrap();
        assert!(matches!(
            delete.folder,
            FolderSubcommands::Delete(DeleteFolderCommand { force: true, .. })
        ));
        let restore = Cli::try_parse_from(["x", "restore", "555", "--dry-run"]).unwrap();
        assert!(matches!(
            restore.folder,
            FolderSubcommands::Restore(RestoreFolderCommand { dry_run: true, .. })
        ));
        assert!(Cli::try_parse_from(["x", "create", "--space", "ENG"]).is_err());
    }
}
