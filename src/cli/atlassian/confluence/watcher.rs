//! CLI commands for managing Confluence page watchers.
//!
//! Confluence's public API exposes per-user watch state (check / add / remove),
//! not a list of every watcher on a page (that requires admin and is not part
//! of the stable REST surface), so — unlike `jira watcher` — this offers
//! `status` rather than `list`.

use std::io::{self, BufRead, Write};

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::request_url::path_segment;
use crate::cli::atlassian::helpers::create_client;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};

/// Manages watchers on a Confluence page.
#[derive(Parser)]
pub struct WatcherCommand {
    /// The watcher subcommand to execute.
    #[command(subcommand)]
    pub command: WatcherSubcommands,
}

/// Watcher subcommands.
#[derive(Subcommand)]
pub enum WatcherSubcommands {
    /// Reports whether a user watches a page (mirrors the `confluence_watcher_status` MCP tool).
    Status(WatchArgs),
    /// Adds a watcher to a page (mirrors the `confluence_watcher_add` MCP tool).
    Add(WatchArgs),
    /// Removes a watcher from a page (mirrors the `confluence_watcher_remove` MCP tool).
    Remove(RemoveWatcherCommand),
}

impl WatcherCommand {
    /// Executes the watcher command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            WatcherSubcommands::Status(args) => args.run_status().await,
            WatcherSubcommands::Add(args) => args.run_add().await,
            WatcherSubcommands::Remove(cmd) => cmd.execute().await,
        }
    }
}

/// Shared arguments for the watcher subcommands.
#[derive(Parser)]
pub struct WatchArgs {
    /// Confluence page (content) ID.
    pub id: String,

    /// Atlassian `accountId` of the user. Defaults to the authenticated user.
    #[arg(long)]
    pub account_id: Option<String>,
}

impl WatchArgs {
    async fn run_status(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let status = api
            .is_watching_content(&self.id, self.account_id.as_deref())
            .await?;
        let who = self.account_id.as_deref().unwrap_or("you");
        println!(
            "{who} {} watching page {}.",
            if status.watching {
                "are/is"
            } else {
                "are/is NOT"
            },
            self.id
        );
        Ok(())
    }

    async fn run_add(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        api.add_content_watcher(&self.id, self.account_id.as_deref())
            .await?;
        let who = self.account_id.as_deref().unwrap_or("you");
        println!("Added watcher {who} to page {}.", self.id);
        Ok(())
    }
}

/// Removes a watcher from a Confluence page.
///
/// Prompts for confirmation unless `--force`.
#[derive(Parser)]
pub struct RemoveWatcherCommand {
    /// The page and the user to stop watching it.
    #[command(flatten)]
    pub watch: WatchArgs,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be removed without making any API calls.
    #[arg(long)]
    pub dry_run: bool,
}

impl RemoveWatcherCommand {
    /// Removes the watcher.
    async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = io::BufReader::new(io::stdin());
        let mut writer = io::stdout();
        self.execute_with_io(&api, &mut reader, &mut writer).await
    }

    /// Inner form taking explicit API and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        api: &ConfluenceApi,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let WatchArgs { id, account_id } = &self.watch;
        path_segment("content ID", id)?;
        let who = account_id.as_deref().unwrap_or("you");
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &format!("Remove watcher {who} from page {id}? [y/N] "),
                dry_run_message: &format!("Would remove watcher {who} from page {id}."),
                force: self.force,
                dry_run: self.dry_run,
            },
            reader,
            writer,
        )?;
        if outcome == GuardOutcome::Proceed {
            api.remove_content_watcher(id, account_id.as_deref())
                .await?;
            writeln!(writer, "Removed watcher {who} from page {id}.")?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn watcher_command_status_variant() {
        let cmd = WatcherCommand {
            command: WatcherSubcommands::Status(WatchArgs {
                id: "12345".to_string(),
                account_id: None,
            }),
        };
        assert!(matches!(cmd.command, WatcherSubcommands::Status(_)));
    }

    #[test]
    fn watcher_command_add_variant() {
        let cmd = WatcherCommand {
            command: WatcherSubcommands::Add(WatchArgs {
                id: "12345".to_string(),
                account_id: Some("acc-1".to_string()),
            }),
        };
        assert!(matches!(cmd.command, WatcherSubcommands::Add(_)));
    }

    fn remove_command(force: bool, dry_run: bool) -> RemoveWatcherCommand {
        RemoveWatcherCommand {
            watch: WatchArgs {
                id: "12345".to_string(),
                account_id: None,
            },
            force,
            dry_run,
        }
    }

    #[test]
    fn watcher_command_remove_variant() {
        let cmd = WatcherCommand {
            command: WatcherSubcommands::Remove(remove_command(false, false)),
        };
        assert!(matches!(cmd.command, WatcherSubcommands::Remove(_)));
    }

    /// Runs `command` against a site accepting the removal, with `input` on
    /// standard input; returns its result, its output and the requests made.
    async fn run_remove(
        command: RemoveWatcherCommand,
        input: &[u8],
    ) -> (Result<()>, String, Vec<wiremock::Request>) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let mut reader = io::Cursor::new(input.to_vec());
        let mut writer = Vec::<u8>::new();
        let result = command
            .execute_with_io(&api, &mut reader, &mut writer)
            .await;
        let requests = server.received_requests().await.unwrap();
        (result, String::from_utf8(writer).unwrap(), requests)
    }

    #[tokio::test]
    async fn remove_asks_before_removing() {
        let (result, out, requests) = run_remove(remove_command(false, false), b"n\n").await;
        result.unwrap();
        assert_eq!(
            out,
            "Remove watcher you from page 12345? [y/N] Cancelled.\n"
        );
        assert!(requests.is_empty());

        let (result, out, requests) = run_remove(remove_command(false, false), b"y\n").await;
        result.unwrap();
        assert!(
            out.ends_with("Removed watcher you from page 12345.\n"),
            "{out}"
        );
        assert_eq!(requests.len(), 1);
    }

    #[tokio::test]
    async fn remove_without_an_answer_fails_and_removes_nothing() {
        let (result, _, requests) = run_remove(remove_command(false, false), b"").await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("Pass --force"), "{err}");
        assert!(requests.is_empty());
    }

    #[tokio::test]
    async fn remove_dry_run_only_describes_the_removal() {
        for force in [false, true] {
            let (result, out, requests) = run_remove(remove_command(force, true), b"").await;
            result.unwrap();
            assert_eq!(out, "Would remove watcher you from page 12345.\n");
            assert!(requests.is_empty());
        }
    }

    #[tokio::test]
    async fn remove_rejects_an_invalid_page_id_before_asking() {
        let mut command = remove_command(false, true);
        command.watch.id = "1/2".to_string();
        let (result, out, requests) = run_remove(command, b"y\n").await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Invalid content ID"));
        assert_eq!(out, "");
        assert!(requests.is_empty());
    }

    // ── execute() end-to-end (drives create_client + the API call) ──

    fn watch_mock(method: &str) -> wiremock::Mock {
        wiremock::Mock::given(wiremock::matchers::method(method))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/user/watch/content/12345",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(1)
    }

    #[tokio::test]
    async fn status_execute_reports_watching() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/user/watch/content/12345",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"watching": true})),
            )
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        WatchArgs {
            id: "12345".to_string(),
            account_id: None,
        }
        .run_status()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn status_execute_reports_not_watching_for_account() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/user/watch/content/12345",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"watching": false})),
            )
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        WatchArgs {
            id: "12345".to_string(),
            account_id: Some("acc-1".to_string()),
        }
        .run_status()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn add_execute_posts_watcher() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        watch_mock("POST").mount(&server).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        // Routed through the parent so the `Add` dispatch arm is covered too.
        WatcherCommand {
            command: WatcherSubcommands::Add(WatchArgs {
                id: "12345".to_string(),
                account_id: Some("acc-1".to_string()),
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn remove_execute_deletes_watcher() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        watch_mock("DELETE").mount(&server).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        // Routed through the parent so the `Remove` dispatch arm is covered too.
        WatcherCommand {
            command: WatcherSubcommands::Remove(remove_command(true, false)),
        }
        .execute()
        .await
        .unwrap();
    }
}
