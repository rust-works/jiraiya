//! CLI command for assigning a JIRA issue.

use std::io::{self, Write};

use anyhow::{Context, Result};
use clap::Parser;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_assign::{AssigneeKind, JiraAssignment};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal::{self, safe_writeln};

/// Assigns an issue to a user, unassigns it, or gives it the project's
/// default assignee. The help text is on `JiraSubcommands::Assign`.
#[derive(Parser)]
pub struct AssignCommand {
    /// Issue key (e.g., "PROJ-123"). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// The assignee: a display name or email (looked up among the users who
    /// can be assigned the issue), an account ID (a user name on Server and
    /// Data Center), `me`, `none` (unassign) or `default` (the project's
    /// default assignee).
    #[arg(value_name = "USER")]
    pub user: String,

    /// Shows the request without sending it. A name, email or `me` is still
    /// looked up; nothing else is checked.
    #[arg(long)]
    pub dry_run: bool,
}

impl AssignCommand {
    /// Assigns the issue.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_assign(
            &client,
            &self.key,
            &self.user,
            self.dry_run,
            &mut io::stdout(),
        )
        .await
    }
}

/// Assigns `key` to `user`, or with `dry_run` shows the request, using the
/// given client.
pub(crate) async fn run_assign(
    client: &AtlassianClient,
    key: &str,
    user: &str,
    dry_run: bool,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let assignment = client.resolve_assignment(key, user).await?;
    if dry_run {
        let path = client.assign_issue_path(key)?;
        let body = serde_json::to_string_pretty(&assignment.body())
            .context("Failed to render the request")?;
        let body = terminal::json(&body);
        safe_writeln!(
            writer,
            "Would {}.\n\nPUT {path}\n{body}",
            terminal::line(&action("assign", "unassign", &assignment))
        )?;
        return Ok(());
    }
    client.assign_issue(&assignment).await?;
    let done = action("Assigned", "Unassigned", &assignment);
    safe_writeln!(writer, "{}.", terminal::line(&done))?;
    Ok(())
}

/// What `assignment` does, in a sentence starting with `assign` or
/// `unassign` (as given, so either tense).
fn action(assign: &str, unassign: &str, assignment: &JiraAssignment) -> String {
    let key = &assignment.key;
    match assignment.assignee {
        AssigneeKind::Nobody => format!("{unassign} {key}"),
        _ => format!("{assign} {key} to {}", assignment.describe()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    const ALICE: &str = "123456:00000000-0000-0000-0000-00000000000a";

    fn cloud(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap()
    }

    async fn mount_put(server: &MockServer, body: serde_json::Value) {
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1/assignee"))
            .and(body_json(body))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(server)
            .await;
    }

    async fn run(server: &MockServer, user: &str, dry_run: bool) -> String {
        let mut out = Vec::new();
        run_assign(&cloud(server), "PROJ-1", user, dry_run, &mut out)
            .await
            .unwrap();
        String::from_utf8(out).unwrap()
    }

    #[tokio::test]
    async fn assigns_a_user_by_name() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/assignable/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"accountId": ALICE, "displayName": "Alice Example", "active": true}
            ])))
            .mount(&server)
            .await;
        mount_put(&server, serde_json::json!({"accountId": ALICE})).await;
        assert_eq!(
            run(&server, "Alice Example", false).await,
            format!("Assigned PROJ-1 to Alice Example (account ID {ALICE}).\n")
        );
    }

    #[tokio::test]
    async fn unassigns() {
        let server = MockServer::start().await;
        mount_put(&server, serde_json::json!({"accountId": null})).await;
        assert_eq!(run(&server, "none", false).await, "Unassigned PROJ-1.\n");
    }

    #[tokio::test]
    async fn gives_the_default_assignee() {
        let server = MockServer::start().await;
        mount_put(&server, serde_json::json!({"accountId": "-1"})).await;
        assert_eq!(
            run(&server, "default", false).await,
            "Assigned PROJ-1 to the project's default assignee.\n"
        );
    }

    #[tokio::test]
    async fn a_dry_run_shows_the_request_and_sends_nothing() {
        let server = MockServer::start().await;
        assert_eq!(
            run(&server, ALICE, true).await,
            format!(
                "Would assign PROJ-1 to account ID {ALICE}.\n\n\
                 PUT /rest/api/3/issue/PROJ-1/assignee\n\
                 {{\n  \"accountId\": \"{ALICE}\"\n}}\n"
            )
        );
        assert_eq!(
            run(&server, "none", true).await,
            "Would unassign PROJ-1.\n\nPUT /rest/api/3/issue/PROJ-1/assignee\n\
             {\n  \"accountId\": null\n}\n"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    fn pat(server: &MockServer) -> AtlassianClient {
        AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    #[tokio::test]
    async fn on_server_a_user_is_assigned_by_user_name() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/assignable/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"name": "alice", "key": "JIRAUSER-1", "displayName": "Alice Example",
                 "active": true}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/2/issue/PROJ-1/assignee"))
            .and(body_json(serde_json::json!({"name": "alice"})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let mut out = Vec::new();
        run_assign(&pat(&server), "PROJ-1", "Alice Example", false, &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Assigned PROJ-1 to Alice Example (user name alice).\n"
        );
    }

    #[tokio::test]
    async fn on_server_a_dry_run_shows_the_v2_request() {
        let server = MockServer::start().await;
        let mut out = Vec::new();
        run_assign(&pat(&server), "PROJ-1", "none", true, &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Would unassign PROJ-1.\n\nPUT /rest/api/2/issue/PROJ-1/assignee\n\
             {\n  \"name\": null\n}\n"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failed_write_is_reported() {
        use crate::test_support::failing_io::FailingWriter;
        let server = MockServer::start().await;
        mount_put(&server, serde_json::json!({"accountId": null})).await;
        // The dry run's preview, then the line after a real assignment.
        for dry_run in [true, false] {
            let err = run_assign(
                &cloud(&server),
                "PROJ-1",
                "none",
                dry_run,
                &mut FailingWriter,
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains("simulated write failure"));
        }
    }

    #[test]
    fn parses_a_key_url_and_requires_a_user() {
        use clap::Parser as _;
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            assign: AssignCommand,
        }
        let cli = Cli::try_parse_from([
            "x",
            "https://example.atlassian.net/browse/PROJ-7",
            "me",
            "--dry-run",
        ])
        .unwrap();
        assert_eq!(cli.assign.key, "PROJ-7");
        assert_eq!(cli.assign.user, "me");
        assert!(cli.assign.dry_run);
        assert!(Cli::try_parse_from(["x", "PROJ-7"]).is_err());
    }
}
