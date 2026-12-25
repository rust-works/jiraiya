//! CLI commands for JIRA issue watchers.

use anyhow::Result;
use clap::{Parser, Subcommand};

use std::io::{self, BufRead, Write};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::{named_by_user_name, JiraWatcherList};
use crate::atlassian::request_url::path_segment;
use crate::cli::atlassian::format::{print_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::safe_writeln;

/// Manages watchers on a JIRA issue.
#[derive(Parser)]
pub struct WatcherCommand {
    /// The watcher subcommand to execute.
    #[command(subcommand)]
    pub command: WatcherSubcommands,
}

/// Watcher subcommands.
#[derive(Subcommand)]
pub enum WatcherSubcommands {
    /// Lists current watchers on an issue (mirrors the `jira_watcher_list` MCP tool).
    List(ListCommand),
    /// Adds a user as a watcher on an issue (mirrors the `jira_watcher_add` MCP tool).
    Add(AddCommand),
    /// Removes a user from watchers on an issue (mirrors the `jira_watcher_remove` MCP tool).
    Remove(RemoveCommand),
}

impl WatcherCommand {
    /// Executes the watcher command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            WatcherSubcommands::List(cmd) => cmd.execute().await,
            WatcherSubcommands::Add(cmd) => cmd.execute().await,
            WatcherSubcommands::Remove(cmd) => cmd.execute().await,
        }
    }
}

/// Lists current watchers on an issue.
#[derive(Parser)]
pub struct ListCommand {
    /// Issue key (e.g., "PROJ-123"). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Fetches and displays watchers.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_list(&client, &self.key, &self.output).await
    }
}

/// Fetches and displays watchers using the given client.
async fn run_list(client: &AtlassianClient, key: &str, output: &OutputFormat) -> Result<()> {
    let result = client.get_watchers(key).await?;
    print_listing(&result, output, || watchers_listing(&result))
}

/// Adds a user as a watcher on an issue.
#[derive(Parser)]
pub struct AddCommand {
    /// Issue key (e.g., "PROJ-123"). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Account ID of the user to add, or on Server/Data Center their user
    /// name (not a display name or email: `jira user search` finds one).
    #[arg(long)]
    pub user: String,
}

impl AddCommand {
    /// Adds the user as a watcher.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_add(&client, &self.key, &self.user, &mut io::stdout()).await
    }
}

/// Adds a watcher using the given client, and says whether anything changed.
async fn run_add(
    client: &AtlassianClient,
    key: &str,
    user: &str,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    if client.add_watcher_if_absent(key, user).await? {
        safe_writeln!(writer, "Added watcher {user} to {key}.")?;
    } else {
        safe_writeln!(
            writer,
            "{user} is already watching {key}; nothing was added."
        )?;
    }
    Ok(())
}

/// Removes a user from watchers on an issue.
#[derive(Parser)]
pub struct RemoveCommand {
    /// Issue key (e.g., "PROJ-123"). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Account ID of the user to remove, or on Server/Data Center their user
    /// name (not a display name or email: `jira user search` finds one).
    #[arg(long)]
    pub user: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be removed without removing it. Reads the issue's
    /// watchers.
    #[arg(long)]
    pub dry_run: bool,
}

impl RemoveCommand {
    /// Removes the user from watchers.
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
        // Read the watchers first, so a missing issue fails here and a user
        // who is not watching is not asked about (rust-works/jiraiya#542).
        // `--force` alone skips the read, as it skips the prompt.
        let target = if !self.force || self.dry_run {
            let Some(named) = client.watcher_removal_target(&self.key, &self.user).await? else {
                safe_writeln!(
                    writer,
                    "{} is not watching {}; nothing {}.",
                    self.user,
                    self.key,
                    if self.dry_run {
                        "would be removed"
                    } else {
                        "was removed"
                    }
                )?;
                return Ok(());
            };
            named
        } else {
            format!("watcher {}", self.user)
        };
        let prompt = format!("Remove {target} from {}? [y/N] ", self.key);
        let dry_run_message = format!("Would remove {target} from {}.", self.key);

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
                if client
                    .remove_watcher_if_present(&self.key, &self.user)
                    .await?
                {
                    safe_writeln!(writer, "Removed watcher {} from {}.", self.user, self.key)?;
                } else {
                    safe_writeln!(
                        writer,
                        "{} is not watching {}; nothing was removed.",
                        self.user,
                        self.key
                    )?;
                }
                Ok(())
            }
            GuardOutcome::Cancelled | GuardOutcome::DryRun => Ok(()),
        }
    }
}

/// The watchers as a listing.
fn watchers_listing(result: &JiraWatcherList) -> Listing {
    let heading = if named_by_user_name(
        result
            .watchers
            .iter()
            .map(|w| (w.account_id.as_str(), w.name.as_deref())),
    ) {
        "USERNAME"
    } else {
        "ACCOUNT ID"
    };
    let columns = [Column::new("NAME"), Column::new(heading).min_width(10)];
    let rows = result
        .watchers
        .iter()
        .map(|watcher| vec![Cell::new(&watcher.display_name), Cell::new(watcher.id())]);
    // The rule spans the identifiers, the last column.
    Listing::new(Table::new(columns).full_rule().rows(rows))
        .empty_text("No watchers found.")
        .note(format!("{} watcher(s) total.", result.watch_count))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_types::JiraUser;
    use crate::cli::atlassian::format::Columnar;

    fn sample_user(name: &str, account_id: &str) -> JiraUser {
        JiraUser {
            display_name: name.to_string(),
            email_address: None,
            account_id: account_id.to_string(),
            name: None,
            key: None,
        }
    }

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    /// Answers `GET .../PROJ-1/watchers` with these account IDs.
    async fn mount_watchers(server: &wiremock::MockServer, ids: &[&str]) {
        let watchers: Vec<_> = ids
            .iter()
            .map(|id| serde_json::json!({"accountId": id, "displayName": id}))
            .collect();
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "watchCount": ids.len(),
                    "watchers": watchers
                })),
            )
            .mount(server)
            .await;
    }

    /// Answers `GET /rest/api/3/user?accountId=` with `status`.
    async fn mount_user_lookup(server: &wiremock::MockServer, status: u16) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/user"))
            .respond_with(wiremock::ResponseTemplate::new(status).set_body_json(
                serde_json::json!({"accountId": "abc", "displayName": "A", "active": true}),
            ))
            .expect(1)
            .mount(server)
            .await;
    }

    /// Fails the test if `method` reaches the watchers endpoint.
    async fn forbid_write(server: &wiremock::MockServer, method: &str) {
        wiremock::Mock::given(wiremock::matchers::method(method))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(0)
            .mount(server)
            .await;
    }

    // -- print_watchers ------------------------------------------------

    #[test]
    fn watchers_listing_without_watchers() {
        let result = JiraWatcherList {
            watchers: vec![],
            watch_count: 0,
        };
        assert_eq!(
            watchers_listing(&result).table_view(),
            "No watchers found.\n"
        );
    }

    #[test]
    fn watchers_listing_orders_its_columns() {
        let result = JiraWatcherList {
            watchers: vec![sample_user("Alice", "abc123"), sample_user("Bob", "def456")],
            watch_count: 2,
        };
        let listing = watchers_listing(&result);
        assert_eq!(
            listing.csv_view(),
            "NAME,ACCOUNT ID\r\nAlice,abc123\r\nBob,def456\r\n"
        );
        assert_eq!(
            listing.table_view(),
            "NAME   ACCOUNT ID\n-----  ----------\nAlice  abc123\nBob    def456\n\
             \n2 watcher(s) total.\n"
        );
    }

    #[test]
    fn watchers_listing_count_exceeds_list() {
        let result = JiraWatcherList {
            watchers: vec![sample_user("Alice", "abc123")],
            watch_count: 5,
        };
        let (_, notes) = watchers_listing(&result).rendered(Columnar::Plain);
        assert_eq!(notes, "5 watcher(s) total.\n");
    }

    // -- run_list -------------------------------------------------------

    #[tokio::test]
    async fn run_list_table_output() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "watchCount": 1,
                    "watchers": [{"accountId": "abc123", "displayName": "Alice"}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let result = run_list(&client, "PROJ-1", &OutputFormat::Table).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn run_list_json_output() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "watchCount": 0,
                    "watchers": []
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let result = run_list(&client, "PROJ-1", &OutputFormat::Json).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn run_list_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/NOPE-1/watchers",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_list(&client, "NOPE-1", &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    // -- run_add --------------------------------------------------------

    #[tokio::test]
    async fn run_add_success() {
        let server = wiremock::MockServer::start().await;
        mount_watchers(&server, &["other"]).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!(
                "000000000000000000abc123"
            )))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let mut out = Vec::new();
        run_add(&client, "PROJ-1", "000000000000000000abc123", &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Added watcher 000000000000000000abc123 to PROJ-1.\n"
        );
    }

    /// Jira answers an add for a watcher it already lists with success; the
    /// command sends nothing and says so instead of reporting an add.
    #[tokio::test]
    async fn run_add_already_watching_sends_nothing() {
        let server = wiremock::MockServer::start().await;
        mount_watchers(&server, &["000000000000000000abc123"]).await;
        forbid_write(&server, "POST").await;

        let client = mock_client(&server.uri());
        let mut out = Vec::new();
        run_add(&client, "PROJ-1", "000000000000000000abc123", &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "000000000000000000abc123 is already watching PROJ-1; nothing was added.\n"
        );
    }

    /// Jira answers an add for an unknown account with a bare 404; the error
    /// names the account instead.
    #[tokio::test]
    async fn run_add_unknown_account_is_named() {
        let server = wiremock::MockServer::start().await;
        mount_watchers(&server, &[]).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(404)
                    .set_body_string(r#"{"errorMessages":[],"errors":{}}"#),
            )
            .expect(1)
            .mount(&server)
            .await;
        mount_user_lookup(&server, 404).await;

        let client = mock_client(&server.uri());
        let mut out = Vec::new();
        let err = run_add(&client, "PROJ-1", "00000000000000000000dead", &mut out)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Jira found no user with the account ID `00000000000000000000dead`"),
            "{err}"
        );
        assert!(err.contains("jira user search"), "{err}");
        assert!(out.is_empty());
    }

    #[tokio::test]
    async fn run_add_api_error() {
        let server = wiremock::MockServer::start().await;
        mount_watchers(&server, &[]).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_add(
            &client,
            "PROJ-1",
            "000000000000000000abc123",
            &mut Vec::new(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn run_add_propagates_a_failed_print() {
        use crate::test_support::failing_io::FailingWriter;
        for watching in [&["000000000000000000abc123"][..], &[]] {
            let server = wiremock::MockServer::start().await;
            mount_watchers(&server, watching).await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(wiremock::ResponseTemplate::new(204))
                .mount(&server)
                .await;
            let client = mock_client(&server.uri());
            let err = run_add(
                &client,
                "PROJ-1",
                "000000000000000000abc123",
                &mut FailingWriter,
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains("simulated write failure"));
        }
    }

    /// End-to-end exercise of the public `AddCommand::execute()` wrapper.
    #[tokio::test]
    async fn add_execute_drives_create_client_and_calls_api() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        mount_watchers(&server, &[]).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        AddCommand {
            key: "PROJ-1".to_string(),
            user: "000000000000000000000abc".to_string(),
        }
        .execute()
        .await
        .unwrap();
    }

    // -- dispatch -------------------------------------------------------

    #[test]
    fn watcher_command_list_variant() {
        let cmd = WatcherCommand {
            command: WatcherSubcommands::List(ListCommand {
                key: "PROJ-1".to_string(),
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, WatcherSubcommands::List(_)));
    }

    #[test]
    fn watcher_command_add_variant() {
        let cmd = WatcherCommand {
            command: WatcherSubcommands::Add(AddCommand {
                key: "PROJ-1".to_string(),
                user: "abc123".to_string(),
            }),
        };
        assert!(matches!(cmd.command, WatcherSubcommands::Add(_)));
    }

    #[test]
    fn watcher_command_remove_variant() {
        let cmd = WatcherCommand {
            command: WatcherSubcommands::Remove(RemoveCommand {
                key: "PROJ-1".to_string(),
                user: "abc123".to_string(),
                force: true,
                dry_run: false,
            }),
        };
        assert!(matches!(cmd.command, WatcherSubcommands::Remove(_)));
    }

    #[test]
    fn remove_command_dry_run_field_default_false() {
        let cmd = RemoveCommand {
            key: "PROJ-1".to_string(),
            user: "abc123".to_string(),
            force: false,
            dry_run: false,
        };
        assert!(!cmd.force);
        assert!(!cmd.dry_run);
    }

    // -- RemoveCommand::execute_with_io -------------------------------

    #[tokio::test]
    async fn remove_execute_force_calls_api() {
        let server = wiremock::MockServer::start().await;
        mount_watchers(&server, &["000000000000000000000abc"]).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .and(wiremock::matchers::query_param(
                "accountId",
                "000000000000000000000abc",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = RemoveCommand {
            key: "PROJ-1".to_string(),
            user: "000000000000000000000abc".to_string(),
            force: true,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Removed watcher 000000000000000000000abc from PROJ-1."));
    }

    /// The dry run reads the watchers (rust-works/jiraiya#542) and sends no
    /// write.
    #[tokio::test]
    async fn remove_execute_dry_run_reads_the_watchers_and_sends_no_write() {
        let server = wiremock::MockServer::start().await;
        mount_watchers(&server, &["000000000000000000000abc"]).await;

        let client = mock_client(&server.uri());
        let cmd = RemoveCommand {
            key: "PROJ-1".to_string(),
            user: "000000000000000000000abc".to_string(),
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
            "Would remove watcher 000000000000000000000abc from PROJ-1.\n"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// The watcher is named by the display name Jira lists.
    #[tokio::test]
    async fn remove_execute_names_the_watcher_from_the_list() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "watchCount": 1,
                    "watchers": [{"accountId": "000000000000000000000abc", "displayName": "A User"}]
                })),
            )
            .mount(&server)
            .await;
        let cmd = RemoveCommand {
            dry_run: true,
            force: false,
            ..force_remove("000000000000000000000abc")
        };
        let client = mock_client(&server.uri());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut std::io::Cursor::new(Vec::new()), &mut output)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "Would remove watcher 000000000000000000000abc (A User) from PROJ-1.\n"
        );
    }

    /// A user who is not watching has nothing to remove: the dry run says so,
    /// and the prompt is not asked.
    #[tokio::test]
    async fn remove_execute_dry_run_and_prompt_say_when_not_watching() {
        for (dry_run, said) in [(true, "would be removed"), (false, "was removed")] {
            let server = wiremock::MockServer::start().await;
            mount_watchers(&server, &["other"]).await;
            mount_user_lookup(&server, 200).await;
            let cmd = RemoveCommand {
                dry_run,
                force: false,
                ..force_remove("000000000000000000000abc")
            };
            let client = mock_client(&server.uri());
            let mut output = Vec::<u8>::new();
            // No answer is given: asking would fail on the end of the input.
            cmd.execute_with_io(&client, &mut std::io::Cursor::new(Vec::new()), &mut output)
                .await
                .unwrap();
            assert_eq!(
                String::from_utf8(output).unwrap(),
                format!("000000000000000000000abc is not watching PROJ-1; nothing {said}.\n")
            );
            assert!(crate::test_support::writes_sent(&server).await.is_empty());
        }
    }

    /// A missing issue fails the dry run and the prompt, and sends nothing
    /// else.
    #[tokio::test]
    async fn remove_execute_on_a_missing_issue_fails_before_asking() {
        for dry_run in [true, false] {
            let server = wiremock::MockServer::start().await;
            let cmd = RemoveCommand {
                dry_run,
                force: false,
                ..force_remove("000000000000000000000abc")
            };
            let client = mock_client(&server.uri());
            let err = cmd
                .execute_with_io(
                    &client,
                    &mut std::io::Cursor::new(b"y\n".to_vec()),
                    &mut Vec::<u8>::new(),
                )
                .await
                .unwrap_err();
            assert!(
                format!("{err:#}").contains(
                    "Issue PROJ-1 does not exist, or you cannot see it, so nothing was removed"
                ),
                "{err:#}"
            );
            assert!(crate::test_support::writes_sent(&server).await.is_empty());
        }
    }

    /// A user that cannot name a watcher is refused, as the removal refuses it.
    #[tokio::test]
    async fn remove_execute_dry_run_refuses_a_display_name() {
        let server = wiremock::MockServer::start().await;
        let cmd = RemoveCommand {
            dry_run: true,
            force: false,
            ..force_remove("Some Name")
        };
        let client = mock_client(&server.uri());
        let err = cmd
            .execute_with_io(
                &client,
                &mut std::io::Cursor::new(Vec::new()),
                &mut Vec::<u8>::new(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("is not an account ID"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn remove_execute_prompt_yes_calls_api() {
        let server = wiremock::MockServer::start().await;
        mount_watchers(&server, &["000000000000000000000abc"]).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = RemoveCommand {
            key: "PROJ-1".to_string(),
            user: "000000000000000000000abc".to_string(),
            force: false,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Remove watcher 000000000000000000000abc from PROJ-1?"));
        assert!(out.contains("Removed watcher 000000000000000000000abc from PROJ-1."));
    }

    #[tokio::test]
    async fn remove_execute_prompt_no_sends_no_write() {
        let server = wiremock::MockServer::start().await;
        mount_watchers(&server, &["000000000000000000000abc"]).await;

        let client = mock_client(&server.uri());
        let cmd = RemoveCommand {
            key: "PROJ-1".to_string(),
            user: "000000000000000000000abc".to_string(),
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
        assert!(!out.contains("Removed watcher"));
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn remove_execute_force_propagates_api_error() {
        let server = wiremock::MockServer::start().await;
        mount_watchers(&server, &["000000000000000000000abc"]).await;
        mount_user_lookup(&server, 200).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = RemoveCommand {
            key: "PROJ-1".to_string(),
            user: "000000000000000000000abc".to_string(),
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

    /// Force-mode + failing writer covers `?` on the post-API writeln.
    #[tokio::test]
    async fn remove_execute_force_propagates_writeln_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = wiremock::MockServer::start().await;
        mount_watchers(&server, &["000000000000000000000abc"]).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = RemoveCommand {
            key: "PROJ-1".to_string(),
            user: "000000000000000000000abc".to_string(),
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
    async fn remove_execute_dry_run_propagates_guard_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = wiremock::MockServer::start().await;
        mount_watchers(&server, &["000000000000000000000abc"]).await;
        let client = mock_client(&server.uri());
        let cmd = RemoveCommand {
            key: "PROJ-1".to_string(),
            user: "000000000000000000000abc".to_string(),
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

    /// The message that the user is not watching is printed with `?`.
    #[tokio::test]
    async fn remove_execute_not_watching_propagates_a_failed_print() {
        use crate::test_support::failing_io::FailingWriter;
        let server = wiremock::MockServer::start().await;
        mount_watchers(&server, &["other"]).await;
        mount_user_lookup(&server, 200).await;
        let client = mock_client(&server.uri());
        let cmd = RemoveCommand {
            dry_run: true,
            force: false,
            ..force_remove("000000000000000000000abc")
        };
        let err = cmd
            .execute_with_io(
                &client,
                &mut std::io::Cursor::new(Vec::new()),
                &mut FailingWriter,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    /// End-to-end exercise of the public `RemoveCommand::execute()`
    /// wrapper.
    #[tokio::test]
    async fn remove_execute_drives_create_client_and_calls_api() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        mount_watchers(&server, &["000000000000000000000abc"]).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let cmd = RemoveCommand {
            key: "PROJ-1".to_string(),
            user: "000000000000000000000abc".to_string(),
            force: true,
            dry_run: false,
        };
        cmd.execute().await.unwrap();
    }

    fn force_remove(user: &str) -> RemoveCommand {
        RemoveCommand {
            key: "PROJ-1".to_string(),
            user: user.to_string(),
            force: true,
            dry_run: false,
        }
    }

    async fn run_force_remove(server: &wiremock::MockServer, user: &str) -> Result<String> {
        let client = mock_client(&server.uri());
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        force_remove(user)
            .execute_with_io(&client, &mut input, &mut output)
            .await?;
        Ok(String::from_utf8(output).unwrap())
    }

    /// Jira answers the removal of an account that is not watching with
    /// success; the command sends nothing and says so.
    #[tokio::test]
    async fn remove_execute_not_watching_sends_nothing() {
        let server = wiremock::MockServer::start().await;
        mount_watchers(&server, &["other"]).await;
        mount_user_lookup(&server, 200).await;
        forbid_write(&server, "DELETE").await;

        let out = run_force_remove(&server, "000000000000000000000abc")
            .await
            .unwrap();
        assert_eq!(
            out,
            "000000000000000000000abc is not watching PROJ-1; nothing was removed.\n"
        );
    }

    /// Jira answers the removal of an unknown account with a 401 that reads
    /// like rejected credentials; the command names the account instead and
    /// sends no removal.
    #[tokio::test]
    async fn remove_execute_unknown_account_is_named() {
        let server = wiremock::MockServer::start().await;
        mount_watchers(&server, &["other"]).await;
        mount_user_lookup(&server, 404).await;
        forbid_write(&server, "DELETE").await;

        let err = run_force_remove(&server, "00000000000000000000dead")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Jira found no user with the account ID `00000000000000000000dead`"),
            "{err}"
        );
        assert!(!err.contains("credentials"), "{err}");
    }

    /// When the caller cannot see every watcher, an account missing from the
    /// list may still be watching, so the removal is sent and the count read
    /// again; a 401 for it is explained by the account lookup.
    #[tokio::test]
    async fn remove_execute_incomplete_list_sends_the_removal() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"watchCount": 2, "watchers": []})),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"watchCount": 1, "watchers": []})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .and(wiremock::matchers::query_param(
                "accountId",
                "000000000000000000000abc",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let out = run_force_remove(&server, "000000000000000000000abc")
            .await
            .unwrap();
        assert_eq!(
            out,
            "Removed watcher 000000000000000000000abc from PROJ-1.\n"
        );

        server.reset().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/watchers",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"watchCount": 2, "watchers": []})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(
                wiremock::ResponseTemplate::new(401)
                    .set_body_string(r#"{"errorMessages":[],"errors":{}}"#),
            )
            .expect(1)
            .mount(&server)
            .await;
        mount_user_lookup(&server, 404).await;
        let err = run_force_remove(&server, "00000000000000000000dead")
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("Jira found no user with the account ID `00000000000000000000dead`"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn remove_execute_not_watching_propagates_writeln_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = wiremock::MockServer::start().await;
        mount_watchers(&server, &[]).await;
        mount_user_lookup(&server, 200).await;
        let client = mock_client(&server.uri());
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let err = force_remove("000000000000000000000abc")
            .execute_with_io(&client, &mut input, &mut FailingWriter)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    /// Server and Data Center watchers have a user name and no account ID.
    #[tokio::test]
    async fn run_list_prints_server_watchers() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/2/issue/PROJ-1/watchers",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "watchCount": 1,
                    "watchers": [{"name": "fred", "displayName": "Fred", "active": true}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        run_list(&client, "PROJ-1", &OutputFormat::Table)
            .await
            .unwrap();
    }
}
