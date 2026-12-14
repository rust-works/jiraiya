//! CLI command for sending a JIRA issue notification.

use std::io::{self, IsTerminal, Write};

use anyhow::{Context, Result};
use clap::Parser;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_notify::{JiraNotification, NotifyRecipients, NotifyRole, NOTIFY_NOTE};
use crate::cli::atlassian::helpers::{create_client, read_input};
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal::{self, safe_writeln};

/// Emails people about an issue without adding a comment. The help text is
/// on `JiraSubcommands::Notify`.
#[derive(Parser)]
pub struct NotifyCommand {
    /// Issue key (e.g., "PROJ-123"). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// JFM file holding the body. Omitted, the body is read from piped
    /// stdin, or is empty when stdin is a terminal; "-" always reads stdin.
    /// An empty body sends only the subject.
    pub file: Option<String>,

    /// The email's subject.
    #[arg(long)]
    pub subject: String,

    /// The issue's people to notify, comma-separated.
    #[arg(long, value_enum, value_delimiter = ',')]
    pub to: Vec<NotifyRole>,

    /// A user to notify, by account ID, or on Server/Data Center by user name
    /// (repeatable). Find one with `jira user search`.
    #[arg(long = "user", value_name = "ACCOUNT_ID")]
    pub users: Vec<String>,

    /// A group to notify, by name (repeatable).
    #[arg(long = "group", value_name = "NAME")]
    pub groups: Vec<String>,

    /// Shows the request without sending it.
    #[arg(long)]
    pub dry_run: bool,
}

impl NotifyCommand {
    /// Sends the notification.
    pub async fn execute(self) -> Result<()> {
        let input = if reads_no_body(self.file.as_deref(), io::stdin().is_terminal()) {
            String::new() // patchcov: coverage ignore-line reason="process-bound: taken only when the real stdin is a terminal, which a test process does not have; reads_no_body is the tested decision"
        } else {
            read_input(self.file.as_deref())?
        };
        let notification = self.notification(&input)?;
        let (client, _instance_url) = create_client()?;
        run_notify(
            &client,
            &self.key,
            &notification,
            self.dry_run,
            &mut io::stdout(),
        )
        .await
    }

    /// The notification this command sends, with `input` as its body.
    fn notification(&self, input: &str) -> Result<JiraNotification> {
        let to = NotifyRecipients::new(&self.to, &self.users, &self.groups);
        JiraNotification::from_jfm(&self.subject, input, to)
    }
}

/// Whether the body is empty without reading anything: no FILE was given and
/// stdin is a terminal, where reading would wait for input that a
/// subject-only notification does not need.
fn reads_no_body(file: Option<&str>, stdin_is_terminal: bool) -> bool {
    file.is_none() && stdin_is_terminal
}

/// Sends `notification` about `key`, or with `dry_run` shows the request,
/// using the given client.
pub(crate) async fn run_notify(
    client: &AtlassianClient,
    key: &str,
    notification: &JiraNotification,
    dry_run: bool,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let to = notification.to.describe();
    if dry_run {
        let path = client.notify_issue_path(key, notification)?;
        let body = serde_json::to_string_pretty(&notification.body_for(client.jira_user_id()))
            .context("Failed to render the request")?;
        let body = terminal::json(&body);
        safe_writeln!(
            writer,
            "Would send a notification about {key} to {to}.\n\nPOST {path}\n{body}"
        )?;
        return Ok(());
    }
    client.notify_issue(key, notification).await?;
    safe_writeln!(
        writer,
        "Sent a notification about {key} to {to}. {NOTIFY_NOTE}"
    )?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    const ACCOUNT: &str = "123456:00000000-0000-0000-0000-000000000001";

    fn command(to: Vec<NotifyRole>, users: &[&str], groups: &[&str]) -> NotifyCommand {
        NotifyCommand {
            key: "PROJ-1".into(),
            file: None,
            subject: "Release 1.2".into(),
            to,
            users: users.iter().map(|u| (*u).to_string()).collect(),
            groups: groups.iter().map(|g| (*g).to_string()).collect(),
            dry_run: false,
        }
    }

    fn cloud(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap()
    }

    #[tokio::test]
    async fn sends_the_notification_and_says_jira_queues_it() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/notify"))
            .and(body_json(serde_json::json!({
                "subject": "Release 1.2",
                "textBody": "Ready for review.",
                "htmlBody": "<p>Ready for <em>review</em>.</p>",
                "to": {"reporter": true, "users": [{"accountId": ACCOUNT}]},
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let n = command(vec![NotifyRole::Reporter], &[ACCOUNT], &[])
            .notification("Ready for *review*.\n")
            .unwrap();
        let mut out = Vec::new();
        run_notify(&cloud(&server), "PROJ-1", &n, false, &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("Sent a notification about PROJ-1 to the reporter and 1 user. {NOTIFY_NOTE}\n")
        );
    }

    #[tokio::test]
    async fn a_dry_run_shows_the_request_and_sends_nothing() {
        let server = MockServer::start().await;
        let n = command(vec![NotifyRole::Watchers], &[], &["devs"])
            .notification("")
            .unwrap();
        let mut out = Vec::new();
        run_notify(&cloud(&server), "PROJ-1", &n, true, &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Would send a notification about PROJ-1 to the watchers and 1 group.\n\n\
             POST /rest/api/3/issue/PROJ-1/notify\n\
             {\n  \"subject\": \"Release 1.2\",\n  \"to\": {\n    \"groups\": [\n      {\n        \
             \"name\": \"devs\"\n      }\n    ],\n    \"watchers\": true\n  }\n}\n"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn with_a_pat_users_are_named_by_user_name() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/notify"))
            .and(body_json(serde_json::json!({
                "subject": "Release 1.2",
                "to": {"users": [{"name": "ann"}, {"name": "j.doe@example.com"}]},
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = crate::test_support::pat_client(&server.uri());
        let n = command(vec![], &["ann", "j.doe@example.com"], &[])
            .notification("")
            .unwrap();

        let mut out = Vec::new();
        run_notify(&client, "PROJ-1", &n, true, &mut out)
            .await
            .unwrap();
        let shown = String::from_utf8(out).unwrap();
        assert!(
            shown.contains("POST /rest/api/2/issue/PROJ-1/notify"),
            "{shown}"
        );
        assert!(shown.contains("\"name\": \"ann\""), "{shown}");
        assert!(!shown.contains("accountId"), "{shown}");
        assert!(server.received_requests().await.unwrap().is_empty());

        run_notify(&client, "PROJ-1", &n, false, &mut Vec::new())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn jiras_error_is_returned() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "errorMessages": ["Issue does not exist or you do not have permission to see it."],
                "errors": {}
            })))
            .mount(&server)
            .await;
        let n = command(vec![NotifyRole::Reporter], &[], &[])
            .notification("")
            .unwrap();
        let mut out = Vec::new();
        let err = run_notify(&cloud(&server), "PROJ-1", &n, false, &mut out)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("Issue does not exist"),
            "{err:#}"
        );
        assert!(out.is_empty());
    }

    #[tokio::test]
    async fn a_failed_write_is_returned() {
        use crate::test_support::failing_io::FailingWriter;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let n = command(vec![NotifyRole::Reporter], &[], &[])
            .notification("")
            .unwrap();
        for dry_run in [true, false] {
            let err = run_notify(&cloud(&server), "PROJ-1", &n, dry_run, &mut FailingWriter)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("simulated write failure"), "{err}");
        }
    }

    #[test]
    fn a_terminal_without_a_file_gives_an_empty_body() {
        assert!(reads_no_body(None, true));
        assert!(!reads_no_body(None, false));
        assert!(!reads_no_body(Some("-"), true));
        assert!(!reads_no_body(Some("body.md"), true));
    }

    #[test]
    fn a_command_without_recipients_is_refused() {
        let err = command(vec![], &[], &[]).notification("b").unwrap_err();
        assert!(
            err.to_string()
                .starts_with("A notification needs at least one recipient"),
            "{err}"
        );
    }

    #[test]
    fn to_takes_a_comma_separated_list() {
        use clap::Parser as _;
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            notify: NotifyCommand,
        }
        let cli = Cli::try_parse_from([
            "notify",
            "PROJ-1",
            "body.md",
            "--subject",
            "S",
            "--to",
            "reporter,assignee,watchers,voters",
            "--user",
            "a1",
            "--user",
            "b2",
            "--group",
            "devs",
            "--dry-run",
        ])
        .unwrap();
        let n = cli.notify;
        assert_eq!(n.file.as_deref(), Some("body.md"));
        assert_eq!(
            n.to,
            vec![
                NotifyRole::Reporter,
                NotifyRole::Assignee,
                NotifyRole::Watchers,
                NotifyRole::Voters
            ]
        );
        assert_eq!(n.users, ["a1", "b2"]);
        assert_eq!(n.groups, ["devs"]);
        assert!(n.dry_run);
        assert!(
            Cli::try_parse_from(["notify", "PROJ-1", "--subject", "S", "--to", "everyone"])
                .is_err()
        );
        assert!(Cli::try_parse_from(["notify", "PROJ-1", "--to", "reporter"]).is_err());
    }
}
