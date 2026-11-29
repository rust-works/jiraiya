//! CLI commands for incremental JIRA issue label management.
//!
//! Unlike `jira write --set labels=…` (which replaces the whole array), these
//! commands add or remove individual labels via the JIRA `update` verb, leaving
//! the issue's other labels untouched.

use std::io::{self, BufRead, Write};

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::request_url::path_segment;
use crate::cli::atlassian::helpers::create_client;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};

/// Adds or removes labels on a JIRA issue incrementally.
#[derive(Parser)]
pub struct LabelCommand {
    /// The label subcommand to execute.
    #[command(subcommand)]
    pub command: LabelSubcommands,
}

/// Label subcommands.
#[derive(Subcommand)]
pub enum LabelSubcommands {
    /// Adds one or more labels to a JIRA issue (mirrors the `jira_label_add` MCP tool).
    Add(AddCommand),
    /// Removes one or more labels from a JIRA issue (mirrors the `jira_label_remove` MCP tool).
    Remove(RemoveCommand),
}

impl LabelCommand {
    /// Executes the label command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            LabelSubcommands::Add(cmd) => cmd.execute().await,
            LabelSubcommands::Remove(cmd) => cmd.execute().await,
        }
    }
}

/// Adds labels to a JIRA issue.
#[derive(Parser)]
pub struct AddCommand {
    /// JIRA issue key (e.g., PROJ-123).
    pub key: String,

    /// Labels to add (comma-separated). JIRA labels cannot contain spaces.
    #[arg(long, value_delimiter = ',')]
    pub labels: Vec<String>,
}

impl AddCommand {
    /// Adds the labels.
    pub async fn execute(self) -> Result<()> {
        if self.labels.is_empty() {
            anyhow::bail!("No labels supplied: pass --labels a,b,c");
        }
        let (client, _instance_url) = create_client()?;
        client
            .modify_issue_labels(&self.key, &self.labels, &[])
            .await?;
        println!("Added label(s) {} to {}.", self.labels.join(", "), self.key);
        Ok(())
    }
}

/// Removes labels from a JIRA issue.
///
/// Prompts for confirmation unless `--force`.
#[derive(Parser)]
pub struct RemoveCommand {
    /// JIRA issue key (e.g., PROJ-123).
    pub key: String,

    /// Labels to remove (comma-separated).
    #[arg(long, value_delimiter = ',')]
    pub labels: Vec<String>,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be removed without making any API calls.
    #[arg(long)]
    pub dry_run: bool,
}

impl RemoveCommand {
    /// Removes the labels.
    pub async fn execute(self) -> Result<()> {
        if self.labels.is_empty() {
            anyhow::bail!("No labels supplied: pass --labels a,b,c");
        }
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
        let what = format!("label(s) {} from {}", self.labels.join(", "), self.key);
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
            client
                .modify_issue_labels(&self.key, &[], &self.labels)
                .await?;
            writeln!(writer, "Removed {what}.")?;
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
        let cmd = AddCommand {
            key: "PROJ-1".to_string(),
            labels: vec![],
        };
        let err = cmd.execute().await.unwrap_err();
        assert!(err.to_string().contains("No labels supplied"));
    }

    #[tokio::test]
    async fn remove_with_no_labels_errors_before_client() {
        let cmd = RemoveCommand {
            key: "PROJ-1".to_string(),
            labels: vec![],
            force: false,
            dry_run: false,
        };
        let err = cmd.execute().await.unwrap_err();
        assert!(err.to_string().contains("No labels supplied"));
    }

    // ── execute() end-to-end (drives create_client + the PUT) ──

    fn issue_put_mock() -> wiremock::Mock {
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
    }

    #[tokio::test]
    async fn add_execute_drives_create_client_and_puts() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        issue_put_mock().mount(&server).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        AddCommand {
            key: "PROJ-1".to_string(),
            labels: vec!["backend".to_string(), "reviewed".to_string()],
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn remove_execute_drives_create_client_and_puts() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        issue_put_mock().mount(&server).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        // Routed through the parent so the `Remove` dispatch arm is covered too.
        LabelCommand {
            command: LabelSubcommands::Remove(RemoveCommand {
                key: "PROJ-1".to_string(),
                labels: vec!["stale".to_string()],
                force: true,
                dry_run: false,
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    /// Runs a removal against a site accepting it, with `input` on standard
    /// input; returns its result, its output and the requests made.
    async fn run_remove(
        force: bool,
        dry_run: bool,
        input: &[u8],
    ) -> (Result<()>, String, Vec<wiremock::Request>) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let command = RemoveCommand {
            key: "PROJ-1".to_string(),
            labels: vec!["a".to_string(), "b".to_string()],
            force,
            dry_run,
        };
        let mut reader = io::Cursor::new(input.to_vec());
        let mut writer = Vec::<u8>::new();
        let result = command
            .execute_with_io(&client, &mut reader, &mut writer)
            .await;
        let requests = server.received_requests().await.unwrap();
        (result, String::from_utf8(writer).unwrap(), requests)
    }

    #[tokio::test]
    async fn remove_asks_before_removing() {
        let (result, out, requests) = run_remove(false, false, b"n\n").await;
        result.unwrap();
        assert_eq!(out, "Remove label(s) a, b from PROJ-1? [y/N] Cancelled.\n");
        assert!(requests.is_empty());

        let (result, out, requests) = run_remove(false, false, b"y\n").await;
        result.unwrap();
        assert!(
            out.ends_with("Removed label(s) a, b from PROJ-1.\n"),
            "{out}"
        );
        let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"update": {"labels": [{"remove": "a"}, {"remove": "b"}]}})
        );

        let (result, _, requests) = run_remove(false, false, b"").await;
        assert!(result.unwrap_err().to_string().contains("Pass --force"));
        assert!(requests.is_empty());
    }

    #[tokio::test]
    async fn remove_dry_run_only_describes_the_removal() {
        for force in [false, true] {
            let (result, out, requests) = run_remove(force, true, b"").await;
            result.unwrap();
            assert_eq!(out, "Would remove label(s) a, b from PROJ-1.\n");
            assert!(requests.is_empty());
        }
    }
}
