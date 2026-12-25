//! CLI commands for JIRA issue votes.

use anyhow::Result;
use clap::{Parser, Subcommand};

use std::io::{self, BufRead, Write};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::{named_by_user_name, JiraVotes};
use crate::atlassian::request_url::path_segment;
use crate::cli::atlassian::format::{write_listing, Cell, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::safe_writeln;

/// Reads, adds and withdraws your vote on a JIRA issue.
#[derive(Parser)]
pub struct VoteCommand {
    /// The vote subcommand to execute.
    #[command(subcommand)]
    pub command: VoteSubcommands,
}

/// Vote subcommands.
#[derive(Subcommand)]
pub enum VoteSubcommands {
    /// Shows an issue's vote count, whether you have voted, and the voters you may see (mirrors the `jira_vote_list` MCP tool).
    List(ListCommand),
    /// Adds your vote to an issue (mirrors the `jira_vote_add` MCP tool).
    Add(AddCommand),
    /// Withdraws your vote from an issue (mirrors the `jira_vote_remove` MCP tool).
    Remove(RemoveCommand),
}

impl VoteCommand {
    /// Executes the vote command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            VoteSubcommands::List(cmd) => cmd.execute().await,
            VoteSubcommands::Add(cmd) => cmd.execute().await,
            VoteSubcommands::Remove(cmd) => cmd.execute().await,
        }
    }
}

/// Shows an issue's votes.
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
    /// Fetches and displays the votes.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_list(&client, &self.key, &self.output, &mut io::stdout()).await
    }
}

/// Fetches and displays an issue's votes using the given client.
async fn run_list(
    client: &AtlassianClient,
    key: &str,
    output: &OutputFormat,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let votes = client.get_votes(key).await?;
    write_listing(&votes, output, writer, || votes_listing(&votes))
}

/// Adds your vote to an issue.
#[derive(Parser)]
pub struct AddCommand {
    /// Issue key (e.g., "PROJ-123"). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,
}

impl AddCommand {
    /// Adds the vote.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_add(&client, &self.key, &mut io::stdout()).await
    }
}

/// Adds your vote using the given client, and says whether anything changed.
async fn run_add(
    client: &AtlassianClient,
    key: &str,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    if client.add_vote_if_absent(key).await? {
        safe_writeln!(writer, "Added your vote to {key}.")?;
    } else {
        safe_writeln!(
            writer,
            "You have already voted for {key}; nothing was added."
        )?;
    }
    Ok(())
}

/// Withdraws your vote from an issue.
#[derive(Parser)]
pub struct RemoveCommand {
    /// Issue key (e.g., "PROJ-123"). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be withdrawn without withdrawing it. Reads the
    /// issue's votes.
    #[arg(long)]
    pub dry_run: bool,
}

impl RemoveCommand {
    /// Withdraws the vote.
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
        // Read the votes first, so a missing issue fails here and an issue
        // you have not voted for is not asked about
        // (rust-works/jiraiya#542). `--force` alone skips the read, as it
        // skips the prompt.
        if (!self.force || self.dry_run) && !client.vote_removal_target(&self.key).await? {
            safe_writeln!(
                writer,
                "You have not voted for {}; nothing {}.",
                self.key,
                if self.dry_run {
                    "would be withdrawn"
                } else {
                    "was withdrawn"
                }
            )?;
            return Ok(());
        }
        let prompt = format!("Withdraw your vote from {}? [y/N] ", self.key);
        let dry_run_message = format!("Would withdraw your vote from {}.", self.key);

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
                if client.remove_vote_if_present(&self.key).await? {
                    safe_writeln!(writer, "Withdrew your vote from {}.", self.key)?;
                } else {
                    safe_writeln!(
                        writer,
                        "You have not voted for {}; nothing was withdrawn.",
                        self.key
                    )?;
                }
                Ok(())
            }
            GuardOutcome::Cancelled | GuardOutcome::DryRun => Ok(()),
        }
    }
}

/// An issue's votes: `table` shows a summary line and a table of the voters
/// listed; `csv` and `plain` show those voters, and the summary as a footnote.
fn votes_listing(votes: &JiraVotes) -> Listing {
    let yours = if votes.has_voted {
        "you have voted"
    } else {
        "you have not voted"
    };
    let summary = format!("{} vote(s); {yours}.", votes.votes);

    let heading = if named_by_user_name(
        votes
            .voters
            .iter()
            .map(|v| (v.account_id.as_str(), v.name.as_deref())),
    ) {
        "USERNAME"
    } else {
        "ACCOUNT ID"
    };
    let rows = votes
        .voters
        .iter()
        .map(|voter| vec![Cell::new(&voter.display_name), Cell::new(voter.id())]);
    let table = Table::new(["NAME", heading]).rows(rows);

    let listed = votes.voters.len();
    let hidden = (listed < votes.votes as usize).then(|| {
        format!(
            "Jira listed {listed} of the {} voter(s): it shows voters only to users allowed to \
             see them.",
            votes.votes
        )
    });

    let mut text = format!("{summary}\n");
    if !votes.voters.is_empty() {
        text.push('\n');
        text.push_str(&table.text());
    }
    if let Some(hidden) = &hidden {
        text.push_str(&format!("\n{hidden}\n"));
    }
    Listing::new(table)
        .text(text)
        .note(summary)
        .maybe_note(hidden)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_types::JiraUser;
    use crate::cli::atlassian::format::Columnar;
    use crate::test_support::failing_io::FailingWriter;

    const VOTES_PATH: &str = "/rest/api/3/issue/PROJ-1/votes";

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    fn voter(name: &str, account_id: &str) -> JiraUser {
        JiraUser {
            display_name: name.to_string(),
            email_address: None,
            account_id: account_id.to_string(),
            name: None,
            key: None,
        }
    }

    /// Answers `GET .../PROJ-1/votes` with `votes` and `hasVoted`.
    async fn mount_votes(server: &wiremock::MockServer, votes: u32, has_voted: bool) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(VOTES_PATH))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "votes": votes,
                    "hasVoted": has_voted,
                    "voters": [{"accountId": "abc123", "displayName": "Alice"}]
                })),
            )
            .mount(server)
            .await;
    }

    /// Answers `method` on the votes endpoint with 204, `expected` times.
    async fn mount_write(server: &wiremock::MockServer, method: &str, expected: u64) {
        wiremock::Mock::given(wiremock::matchers::method(method))
            .and(wiremock::matchers::path(VOTES_PATH))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(expected)
            .mount(server)
            .await;
    }

    fn printed(votes: &JiraVotes) -> String {
        votes_listing(votes).table_view()
    }

    // -- votes_listing --------------------------------------------------

    #[test]
    fn votes_listing_without_votes() {
        let out = printed(&JiraVotes {
            votes: 0,
            has_voted: false,
            voters: vec![],
        });
        assert_eq!(out, "0 vote(s); you have not voted.\n");
    }

    #[test]
    fn votes_listing_lists_the_voters() {
        let out = printed(&JiraVotes {
            votes: 2,
            has_voted: true,
            voters: vec![voter("Al", "abc123"), voter("Bobby Tables", "def456")],
        });
        assert_eq!(
            out,
            "2 vote(s); you have voted.\n\
             \n\
             NAME          ACCOUNT ID\n\
             ------------  ----------\n\
             Al            abc123\n\
             Bobby Tables  def456\n"
        );
    }

    /// The name column is as wide as the longest name in characters, not
    /// bytes.
    #[test]
    fn votes_listing_sizes_names_by_characters() {
        let out = printed(&JiraVotes {
            votes: 1,
            has_voted: false,
            voters: vec![voter("Zoë Élan", "abc123")],
        });
        assert!(out.contains("\nNAME      ACCOUNT ID\n"), "{out}");
        assert!(out.contains("\n--------  ----------\n"), "{out}");
        assert!(out.contains("\nZoë Élan  abc123\n"), "{out}");
    }

    /// Jira hides voters from users not allowed to see them; the count is
    /// not presented as if nobody voted.
    #[test]
    fn votes_listing_says_when_voters_are_hidden() {
        let out = printed(&JiraVotes {
            votes: 3,
            has_voted: false,
            voters: vec![],
        });
        assert_eq!(
            out,
            "3 vote(s); you have not voted.\n\
             \n\
             Jira listed 0 of the 3 voter(s): it shows voters only to users allowed to see them.\n"
        );
    }

    #[test]
    fn votes_listing_shows_the_voters_as_rows_and_the_summary_apart() {
        let votes = JiraVotes {
            votes: 3,
            has_voted: true,
            voters: vec![voter("Alice", "abc123")],
        };
        let (rows, notes) = votes_listing(&votes).rendered(Columnar::Csv);
        assert_eq!(rows, "NAME,ACCOUNT ID\r\nAlice,abc123\r\n");
        assert_eq!(
            notes,
            "3 vote(s); you have voted.\nJira listed 1 of the 3 voter(s): it shows voters only \
             to users allowed to see them.\n"
        );
    }

    #[test]
    fn votes_listing_propagates_a_failed_write() {
        let votes = JiraVotes {
            votes: 1,
            has_voted: true,
            voters: vec![voter("Alice", "abc123")],
        };
        let err = write_listing(&votes, &OutputFormat::Table, &mut FailingWriter, || {
            votes_listing(&votes)
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("simulated write failure"));
    }

    // -- run_list -------------------------------------------------------

    #[tokio::test]
    async fn run_list_table_output() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 1, true).await;
        let mut out = Vec::new();
        run_list(
            &mock_client(&server.uri()),
            "PROJ-1",
            &OutputFormat::Table,
            &mut out,
        )
        .await
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.starts_with("1 vote(s); you have voted.\n"), "{out}");
        assert!(out.contains("Alice  abc123"), "{out}");
    }

    #[tokio::test]
    async fn run_list_writes_json_to_the_writer() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 1, false).await;
        let mut out = Vec::new();
        run_list(
            &mock_client(&server.uri()),
            "PROJ-1",
            &OutputFormat::Json,
            &mut out,
        )
        .await
        .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(json["votes"], 1);
    }

    #[tokio::test]
    async fn run_list_api_error() {
        let server = wiremock::MockServer::start().await;
        let err = run_list(
            &mock_client(&server.uri()),
            "PROJ-1",
            &OutputFormat::Table,
            &mut Vec::new(),
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("404"), "{err:#}");
    }

    /// End-to-end exercise of the public `ListCommand::execute()` wrapper.
    #[tokio::test]
    async fn list_execute_drives_create_client_and_calls_api() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 1, false).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        ListCommand {
            key: "PROJ-1".to_string(),
            output: OutputFormat::Json,
        }
        .execute()
        .await
        .unwrap();
    }

    // -- run_add --------------------------------------------------------

    #[tokio::test]
    async fn run_add_votes() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 0, false).await;
        mount_write(&server, "POST", 1).await;
        let mut out = Vec::new();
        run_add(&mock_client(&server.uri()), "PROJ-1", &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Added your vote to PROJ-1.\n"
        );
    }

    /// Jira answers a repeated vote with success; the command sends nothing
    /// and says so instead of reporting a vote.
    #[tokio::test]
    async fn run_add_already_voted_sends_nothing() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 1, true).await;
        mount_write(&server, "POST", 0).await;
        let mut out = Vec::new();
        run_add(&mock_client(&server.uri()), "PROJ-1", &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "You have already voted for PROJ-1; nothing was added.\n"
        );
    }

    #[tokio::test]
    async fn run_add_explains_a_refusal() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 0, false).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(VOTES_PATH))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string(
                r#"{"errorMessages":["You cannot vote or change your vote on resolved issues."]}"#,
            ))
            .expect(1)
            .mount(&server)
            .await;
        let mut out = Vec::new();
        let err = run_add(&mock_client(&server.uri()), "PROJ-1", &mut out)
            .await
            .unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("Jira refused to add your vote on PROJ-1"),
            "{message}"
        );
        assert!(message.contains("resolved issues"), "{message}");
        assert!(out.is_empty());
    }

    #[tokio::test]
    async fn run_add_propagates_a_failed_print() {
        for has_voted in [true, false] {
            let server = wiremock::MockServer::start().await;
            mount_votes(&server, 1, has_voted).await;
            mount_write(&server, "POST", u64::from(!has_voted)).await;
            let err = run_add(&mock_client(&server.uri()), "PROJ-1", &mut FailingWriter)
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
        mount_votes(&server, 0, false).await;
        mount_write(&server, "POST", 1).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        AddCommand {
            key: "PROJ-1".to_string(),
        }
        .execute()
        .await
        .unwrap();
    }

    // -- dispatch -------------------------------------------------------

    #[test]
    fn vote_command_variants() {
        let list = VoteCommand {
            command: VoteSubcommands::List(ListCommand {
                key: "PROJ-1".to_string(),
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(list.command, VoteSubcommands::List(_)));
        let add = VoteCommand {
            command: VoteSubcommands::Add(AddCommand {
                key: "PROJ-1".to_string(),
            }),
        };
        assert!(matches!(add.command, VoteSubcommands::Add(_)));
        let remove = VoteCommand {
            command: VoteSubcommands::Remove(force_remove()),
        };
        assert!(matches!(remove.command, VoteSubcommands::Remove(_)));
    }

    /// `VoteCommand::execute` dispatches to the subcommand.
    #[tokio::test]
    async fn vote_command_execute_dispatches() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 1, true).await;
        mount_write(&server, "DELETE", 1).await;
        mount_write(&server, "POST", 0).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        for command in [
            VoteSubcommands::List(ListCommand {
                key: "PROJ-1".to_string(),
                output: OutputFormat::Json,
            }),
            VoteSubcommands::Add(AddCommand {
                key: "PROJ-1".to_string(),
            }),
            VoteSubcommands::Remove(force_remove()),
        ] {
            VoteCommand { command }.execute().await.unwrap();
        }
    }

    // -- RemoveCommand::execute_with_io -------------------------------

    fn force_remove() -> RemoveCommand {
        RemoveCommand {
            key: "PROJ-1".to_string(),
            force: true,
            dry_run: false,
        }
    }

    async fn run_remove(
        server: &wiremock::MockServer,
        cmd: RemoveCommand,
        input: &[u8],
    ) -> Result<String> {
        let client = mock_client(&server.uri());
        let mut input = std::io::Cursor::new(input.to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await?;
        Ok(String::from_utf8(output).unwrap())
    }

    #[tokio::test]
    async fn remove_force_withdraws_the_vote() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 1, true).await;
        mount_write(&server, "DELETE", 1).await;
        let out = run_remove(&server, force_remove(), b"").await.unwrap();
        assert_eq!(out, "Withdrew your vote from PROJ-1.\n");
    }

    /// Jira answers the withdrawal of a vote that is not there with success;
    /// the command sends nothing and says so.
    #[tokio::test]
    async fn remove_without_a_vote_sends_nothing() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 1, false).await;
        mount_write(&server, "DELETE", 0).await;
        let out = run_remove(&server, force_remove(), b"").await.unwrap();
        assert_eq!(
            out,
            "You have not voted for PROJ-1; nothing was withdrawn.\n"
        );
    }

    #[tokio::test]
    async fn remove_prompt_yes_withdraws() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 1, true).await;
        mount_write(&server, "DELETE", 1).await;
        let cmd = RemoveCommand {
            force: false,
            ..force_remove()
        };
        let out = run_remove(&server, cmd, b"y\n").await.unwrap();
        assert!(
            out.contains("Withdraw your vote from PROJ-1? [y/N]"),
            "{out}"
        );
        assert!(out.contains("Withdrew your vote from PROJ-1."), "{out}");
    }

    #[tokio::test]
    async fn remove_prompt_no_sends_no_write() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 1, true).await;
        let cmd = RemoveCommand {
            force: false,
            ..force_remove()
        };
        let out = run_remove(&server, cmd, b"n\n").await.unwrap();
        assert!(out.contains("Cancelled."), "{out}");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// The dry run reads the votes (rust-works/jiraiya#542) and sends no
    /// write.
    #[tokio::test]
    async fn remove_dry_run_reads_the_votes_and_sends_no_write() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 1, true).await;
        let cmd = RemoveCommand {
            force: false,
            dry_run: true,
            ..force_remove()
        };
        let out = run_remove(&server, cmd, b"").await.unwrap();
        assert_eq!(out, "Would withdraw your vote from PROJ-1.\n");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn remove_dry_run_without_a_vote_says_there_is_nothing_to_withdraw() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 1, false).await;
        let cmd = RemoveCommand {
            force: false,
            dry_run: true,
            ..force_remove()
        };
        let out = run_remove(&server, cmd, b"").await.unwrap();
        assert_eq!(
            out,
            "You have not voted for PROJ-1; nothing would be withdrawn.\n"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// `--dry-run` wins over `--force`, and reads all the same.
    #[tokio::test]
    async fn remove_dry_run_with_force_still_reads() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 1, false).await;
        let cmd = RemoveCommand {
            dry_run: true,
            ..force_remove()
        };
        let out = run_remove(&server, cmd, b"").await.unwrap();
        assert!(out.contains("nothing would be withdrawn"), "{out}");
    }

    /// An issue not voted for is not asked about.
    #[tokio::test]
    async fn remove_prompt_without_a_vote_asks_nothing() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 1, false).await;
        let cmd = RemoveCommand {
            force: false,
            ..force_remove()
        };
        // No answer is given: asking would fail on the end of the input.
        let out = run_remove(&server, cmd, b"").await.unwrap();
        assert_eq!(
            out,
            "You have not voted for PROJ-1; nothing was withdrawn.\n"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// A missing issue fails the dry run and the prompt, and sends nothing
    /// else.
    #[tokio::test]
    async fn remove_on_a_missing_issue_fails_before_asking() {
        for dry_run in [true, false] {
            let server = wiremock::MockServer::start().await;
            let cmd = RemoveCommand {
                force: false,
                dry_run,
                ..force_remove()
            };
            let err = run_remove(&server, cmd, b"y\n").await.unwrap_err();
            assert!(
                format!("{err:#}").contains("Jira could not read the votes on PROJ-1"),
                "{err:#}"
            );
            assert!(crate::test_support::writes_sent(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn remove_rejects_a_bad_key_before_asking() {
        let server = wiremock::MockServer::start().await;
        let cmd = RemoveCommand {
            key: "a/b".to_string(),
            ..force_remove()
        };
        let err = run_remove(&server, cmd, b"").await.unwrap_err();
        assert!(err.to_string().contains("Invalid issue key"), "{err}");
    }

    #[tokio::test]
    async fn remove_propagates_api_errors() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 1, true).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(VOTES_PATH))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;
        let err = run_remove(&server, force_remove(), b"").await.unwrap_err();
        assert!(
            format!("{err:#}").contains("Jira refused to withdraw your vote on PROJ-1"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn remove_propagates_a_failed_print() {
        for has_voted in [true, false] {
            let server = wiremock::MockServer::start().await;
            mount_votes(&server, 1, has_voted).await;
            mount_write(&server, "DELETE", u64::from(has_voted)).await;
            let client = mock_client(&server.uri());
            let mut input = std::io::Cursor::new(Vec::<u8>::new());
            let err = force_remove()
                .execute_with_io(&client, &mut input, &mut FailingWriter)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("simulated write failure"));
        }
    }

    /// The message that there is nothing to withdraw is printed with `?`.
    #[tokio::test]
    async fn remove_without_a_vote_propagates_a_failed_print() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 1, false).await;
        let client = mock_client(&server.uri());
        let cmd = RemoveCommand {
            force: false,
            dry_run: true,
            ..force_remove()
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

    /// A dry run with a failing writer covers `?` on the guard.
    #[tokio::test]
    async fn remove_dry_run_propagates_guard_error() {
        let server = wiremock::MockServer::start().await;
        mount_votes(&server, 1, true).await;
        let client = mock_client(&server.uri());
        let cmd = RemoveCommand {
            force: false,
            dry_run: true,
            ..force_remove()
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let err = cmd
            .execute_with_io(&client, &mut input, &mut FailingWriter)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    /// Server and Data Center voters have a user name and no account ID.
    #[test]
    fn votes_listing_names_server_voters_by_user_name() {
        let fred = JiraUser {
            name: Some("fred".to_string()),
            ..voter("Fred", "")
        };
        let out = printed(&JiraVotes {
            votes: 1,
            has_voted: false,
            voters: vec![fred],
        });
        assert!(
            out.contains("\nNAME  USERNAME\n----  --------\nFred  fred\n"),
            "{out}"
        );
    }
}
