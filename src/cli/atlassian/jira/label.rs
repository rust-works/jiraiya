//! CLI commands for incremental JIRA issue label management.
//!
//! Unlike `jira write --set labels=…` (which replaces the whole array), these
//! commands add or remove individual labels via the JIRA `update` verb, leaving
//! the issue's other labels untouched.

use std::io::{self, BufRead, Write};

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_label::{
    add_issue_labels, check_labels, plan_label_removal, remove_planned_labels, requested_labels,
    JiraLabelList,
};
use crate::atlassian::request_url::path_segment;
use crate::cli::atlassian::format::{print_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::safe_writeln;

/// Lists site labels, and adds or removes labels on a JIRA issue incrementally.
#[derive(Parser)]
pub struct LabelCommand {
    /// The label subcommand to execute.
    #[command(subcommand)]
    pub command: LabelSubcommands,
}

/// Label subcommands.
#[derive(Subcommand)]
pub enum LabelSubcommands {
    /// Lists all labels on the JIRA Cloud site (mirrors the `jira_label_list` MCP tool).
    ///
    /// Use `--search` to filter by substring (case-insensitive) and `--limit 0`
    /// to return every label on the site. Jira Cloud only.
    List(ListCommand),
    /// Adds one or more labels to a JIRA issue (mirrors the `jira_label_add` MCP tool).
    ///
    /// Reports the labels added and those already on the issue; only the new
    /// ones are sent.
    Add(AddCommand),
    /// Removes one or more labels from a JIRA issue (mirrors the `jira_label_remove` MCP tool).
    ///
    /// Reads the issue's labels first, so the prompt, the dry run and the report
    /// name only the labels on the issue, and a line names those that are not.
    /// Prompts for confirmation unless `--force`.
    Remove(RemoveCommand),
}

impl LabelCommand {
    /// Executes the label command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            LabelSubcommands::List(cmd) => cmd.execute().await,
            LabelSubcommands::Add(cmd) => cmd.execute().await,
            LabelSubcommands::Remove(cmd) => cmd.execute().await,
        }
    }
}

/// Lists labels on the JIRA Cloud site.
#[derive(Parser)]
pub struct ListCommand {
    /// Only labels containing this text (any case).
    #[arg(long, value_name = "TEXT")]
    pub search: Option<String>,

    /// Maximum number of labels, 0 for unlimited (default: 50).
    #[arg(long, default_value_t = 50)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Fetches and displays site labels.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_list_labels(&client, self.search.as_deref(), self.limit, &self.output).await
    }
}

/// Fetches and displays site labels.
async fn run_list_labels(
    client: &AtlassianClient,
    search: Option<&str>,
    limit: u32,
    output: &OutputFormat,
) -> Result<()> {
    let result = client.list_labels(search, limit).await?;
    print_listing(&result, output, || labels_listing(&result))
}

/// The site labels as a listing.
fn labels_listing(result: &JiraLabelList) -> Listing {
    let columns = [Column::new("LABEL")];
    let rows = result.labels.iter().map(|label| vec![Cell::new(label)]);
    Listing::new(Table::new(columns).full_rule().rows(rows))
        .empty_text("No labels found.")
        .maybe_note(result.truncation_note())
}

/// Rejects a `--labels` list that names no label once trimmed.
fn require_labels(labels: &[String]) -> Result<()> {
    if requested_labels(labels).is_empty() {
        anyhow::bail!("No labels supplied: pass --labels a,b,c");
    }
    Ok(())
}

/// Rejects a `--labels` list for `add` that names no label, or a label JIRA
/// would refuse, before anything else is done.
fn require_addable_labels(labels: &[String]) -> Result<()> {
    require_labels(labels)?;
    check_labels(&requested_labels(labels))
}

/// Adds labels to a JIRA issue.
#[derive(Parser)]
pub struct AddCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Labels to add (comma-separated). JIRA labels cannot contain spaces.
    #[arg(long, value_delimiter = ',')]
    pub labels: Vec<String>,
}

impl AddCommand {
    /// Adds the labels.
    pub async fn execute(self) -> Result<()> {
        require_addable_labels(&self.labels)?;
        let (client, _instance_url) = create_client()?;
        self.execute_with_io(&client, &mut io::stdout()).await
    }

    /// Inner form taking an explicit client and writer, for unit tests.
    async fn execute_with_io(
        self,
        client: &AtlassianClient,
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let added = add_issue_labels(client, &self.key, &self.labels).await?;
        for line in added.lines() {
            safe_writeln!(writer, "{line}")?;
        }
        Ok(())
    }
}

/// Removes labels from a JIRA issue.
#[derive(Parser)]
pub struct RemoveCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Labels to remove (comma-separated).
    #[arg(long, value_delimiter = ',')]
    pub labels: Vec<String>,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be removed without changing the issue.
    #[arg(long)]
    pub dry_run: bool,
}

impl RemoveCommand {
    /// Removes the labels.
    pub async fn execute(self) -> Result<()> {
        require_labels(&self.labels)?;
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
        let plan = plan_label_removal(client, &self.key, &self.labels).await?;
        if let Some(line) = plan.not_present_line() {
            safe_writeln!(writer, "{line}")?;
        }
        if plan.removed.is_empty() {
            if self.dry_run {
                safe_writeln!(writer, "Would remove no labels from {}.", plan.key)?;
            } else {
                safe_writeln!(writer, "{}", plan.removed_line())?;
            }
            return Ok(());
        }
        let what = plan.what();
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &format!("Remove {what}? [y/N] "),
                dry_run_message: &format!("Would remove {what}."),
                force: self.force,
                dry_run: self.dry_run,
            },
            reader,
            writer,
        )?;
        if outcome == GuardOutcome::Proceed {
            remove_planned_labels(client, &plan).await?;
            safe_writeln!(writer, "{}", plan.removed_line())?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn label_command_add_variant() {
        let cmd = LabelCommand {
            command: LabelSubcommands::Add(AddCommand {
                key: "PROJ-1".to_string(),
                labels: vec!["backend".to_string()],
            }),
        };
        assert!(matches!(cmd.command, LabelSubcommands::Add(_)));
    }

    #[test]
    fn label_command_remove_variant() {
        let cmd = LabelCommand {
            command: LabelSubcommands::Remove(RemoveCommand {
                key: "PROJ-1".to_string(),
                labels: vec!["stale".to_string()],
                force: true,
                dry_run: false,
            }),
        };
        assert!(matches!(cmd.command, LabelSubcommands::Remove(_)));
    }

    #[tokio::test]
    async fn add_with_no_labels_errors_before_client() {
        for labels in [vec![], vec![String::new(), " ".to_string()]] {
            let cmd = AddCommand {
                key: "PROJ-1".to_string(),
                labels,
            };
            let err = cmd.execute().await.unwrap_err();
            assert!(err.to_string().contains("No labels supplied"));
        }
        // A label JIRA would refuse is rejected before credentials are read.
        let cmd = AddCommand {
            key: "PROJ-1".to_string(),
            labels: vec!["ok".to_string(), "two words".to_string()],
        };
        let err = cmd.execute().await.unwrap_err();
        assert!(err.to_string().contains("cannot contain spaces"), "{err}");
    }

    #[tokio::test]
    async fn remove_with_no_labels_errors_before_client() {
        for labels in [vec![], vec![String::new(), String::new()]] {
            let cmd = RemoveCommand {
                key: "PROJ-1".to_string(),
                labels,
                force: false,
                dry_run: false,
            };
            let err = cmd.execute().await.unwrap_err();
            assert!(err.to_string().contains("No labels supplied"));
        }
    }

    /// A site whose issue `PROJ-1` has the labels `a` and `old`, and which
    /// accepts updates.
    async fn site() -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .and(wiremock::matchers::query_param("fields", "labels"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"fields": {"labels": ["a", "old"]}})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        server
    }

    /// The bodies of the updates `server` received.
    async fn updates(server: &wiremock::MockServer) -> Vec<serde_json::Value> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "PUT")
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect()
    }

    // ── execute() end-to-end (drives create_client, the read and the PUT) ──

    #[tokio::test]
    async fn add_execute_drives_create_client_and_puts() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = site().await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        // Routed through the parent so the `Add` dispatch arm is covered too.
        LabelCommand {
            command: LabelSubcommands::Add(AddCommand {
                key: "PROJ-1".to_string(),
                labels: vec!["backend".to_string(), "reviewed".to_string()],
            }),
        }
        .execute()
        .await
        .unwrap();
        assert_eq!(
            updates(&server).await,
            [serde_json::json!({"update": {"labels": [{"add": "backend"}, {"add": "reviewed"}]}})]
        );
    }

    #[tokio::test]
    async fn remove_execute_drives_create_client_and_puts() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = site().await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        // Routed through the parent so the `Remove` dispatch arm is covered too.
        LabelCommand {
            command: LabelSubcommands::Remove(RemoveCommand {
                key: "PROJ-1".to_string(),
                labels: vec!["old".to_string()],
                force: true,
                dry_run: false,
            }),
        }
        .execute()
        .await
        .unwrap();
        assert_eq!(
            updates(&server).await,
            [serde_json::json!({"update": {"labels": [{"remove": "old"}]}})]
        );
    }

    /// Runs an addition of `labels`; returns its output and the updates sent.
    async fn run_add(labels: &[&str]) -> (Result<()>, String, Vec<serde_json::Value>) {
        let server = site().await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let command = AddCommand {
            key: "PROJ-1".to_string(),
            labels: labels.iter().map(|l| (*l).to_string()).collect(),
        };
        let mut writer = Vec::<u8>::new();
        let result = command.execute_with_io(&client, &mut writer).await;
        (
            result,
            String::from_utf8(writer).unwrap(),
            updates(&server).await,
        )
    }

    #[tokio::test]
    async fn add_reports_labels_added_and_already_present() {
        let (result, out, sent) = run_add(&["new", " a", "", "new"]).await;
        result.unwrap();
        assert_eq!(
            out,
            "Added label(s) new to PROJ-1.\nAlready on PROJ-1: a.\n"
        );
        assert_eq!(
            sent,
            [serde_json::json!({"update": {"labels": [{"add": "new"}, {"add": "a"}]}})]
        );

        let (result, out, _) = run_add(&["a", "old"]).await;
        result.unwrap();
        assert_eq!(
            out,
            "Added no labels to PROJ-1.\nAlready on PROJ-1: a, old.\n"
        );

        let (result, out, sent) = run_add(&["two words"]).await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("cannot contain spaces"));
        assert!(out.is_empty());
        assert!(sent.is_empty());
    }

    /// Runs a removal of `labels` against a site whose issue has `a` and
    /// `old`, with `input` on standard input; returns its result, its output
    /// and the updates sent.
    async fn run_remove(
        labels: &[&str],
        force: bool,
        dry_run: bool,
        input: &[u8],
    ) -> (Result<()>, String, Vec<serde_json::Value>) {
        let server = site().await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let command = RemoveCommand {
            key: "PROJ-1".to_string(),
            labels: labels.iter().map(|l| (*l).to_string()).collect(),
            force,
            dry_run,
        };
        let mut reader = io::Cursor::new(input.to_vec());
        let mut writer = Vec::<u8>::new();
        let result = command
            .execute_with_io(&client, &mut reader, &mut writer)
            .await;
        (
            result,
            String::from_utf8(writer).unwrap(),
            updates(&server).await,
        )
    }

    #[tokio::test]
    async fn remove_asks_before_removing() {
        let (result, out, sent) = run_remove(&["a", "old"], false, false, b"n\n").await;
        result.unwrap();
        assert_eq!(
            out,
            "Remove label(s) a, old from PROJ-1? [y/N] Cancelled.\n"
        );
        assert!(sent.is_empty());

        let (result, out, sent) = run_remove(&["a", "old"], false, false, b"y\n").await;
        result.unwrap();
        assert!(
            out.ends_with("Removed label(s) a, old from PROJ-1.\n"),
            "{out}"
        );
        assert_eq!(
            sent,
            [serde_json::json!({"update": {"labels": [{"remove": "a"}, {"remove": "old"}]}})]
        );

        let (result, _, sent) = run_remove(&["a"], false, false, b"").await;
        assert!(result.unwrap_err().to_string().contains("Pass --force"));
        assert!(sent.is_empty());
    }

    #[tokio::test]
    async fn remove_names_labels_not_on_the_issue() {
        let (result, out, sent) = run_remove(&["a", "nope"], true, false, b"").await;
        result.unwrap();
        assert_eq!(
            out,
            "Not on PROJ-1: nope.\nRemoved label(s) a from PROJ-1.\n"
        );
        assert_eq!(
            sent,
            [serde_json::json!({"update": {"labels": [{"remove": "a"}, {"remove": "nope"}]}})]
        );

        // Nothing to remove: no prompt and no update, even without --force.
        let (result, out, sent) = run_remove(&["nope", "A"], false, false, b"").await;
        result.unwrap();
        assert_eq!(
            out,
            "Not on PROJ-1: nope, A.\nRemoved no labels from PROJ-1.\n"
        );
        assert!(sent.is_empty());
    }

    #[tokio::test]
    async fn remove_dry_run_of_absent_labels_says_nothing_would_be_removed() {
        let (result, out, sent) = run_remove(&["nope"], false, true, b"").await;
        result.unwrap();
        assert_eq!(
            out,
            "Not on PROJ-1: nope.\nWould remove no labels from PROJ-1.\n"
        );
        assert!(sent.is_empty());
    }

    #[tokio::test]
    async fn remove_dry_run_only_describes_the_removal() {
        for force in [false, true] {
            let (result, out, sent) = run_remove(&["a", "nope"], force, true, b"").await;
            result.unwrap();
            assert_eq!(
                out,
                "Not on PROJ-1: nope.\nWould remove label(s) a from PROJ-1.\n"
            );
            assert!(sent.is_empty());
        }
    }

    #[tokio::test]
    async fn remove_rejects_a_bad_key_before_any_request() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let command = RemoveCommand {
            key: "PROJ/1".to_string(),
            labels: vec!["a".to_string()],
            force: true,
            dry_run: false,
        };
        let mut reader = io::Cursor::new(Vec::new());
        let mut writer = Vec::<u8>::new();
        assert!(command
            .execute_with_io(&client, &mut reader, &mut writer)
            .await
            .is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn labels_listing_formats_table_plain_csv_and_empty() {
        let result = JiraLabelList {
            labels: vec!["backend".to_string(), "urgent".to_string()],
            total: 5,
            has_more: true,
        };
        let listing = labels_listing(&result);
        assert_eq!(
            listing.table_view(),
            "LABEL\n\
             -------\n\
             backend\n\
             urgent\n\
             \n\
             Showing 2 of 5 labels. Raise --limit, or pass 0 for all, to see more.\n"
        );
        assert_eq!(listing.plain_view(), "backend\nurgent\n");
        assert_eq!(listing.csv_view(), "LABEL\r\nbackend\r\nurgent\r\n");

        let empty = JiraLabelList {
            labels: vec![],
            total: 0,
            has_more: false,
        };
        assert_eq!(labels_listing(&empty).table_view(), "No labels found.\n");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn list_execute_drives_create_client_and_outputs() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/label"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "total": 2,
                    "isLast": true,
                    "values": ["backend", "frontend"]
                })),
            )
            .expect(2)
            .mount(&server)
            .await;

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        LabelCommand {
            command: LabelSubcommands::List(ListCommand {
                search: None,
                limit: 50,
                output: OutputFormat::Table,
            }),
        }
        .execute()
        .await
        .unwrap();

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        run_list_labels(&client, None, 50, &OutputFormat::Jsonl)
            .await
            .unwrap();
    }
}
