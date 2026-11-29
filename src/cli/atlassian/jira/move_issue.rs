//! CLI command for moving JIRA issues to another project or issue type.

use std::io::{self, BufRead, Write};

use anyhow::Result;
use clap::Parser;

use super::bulk::{submit_with_io, BulkWriteArgs, IssueSelectionArgs, Submission, WaitPolicy};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_bulk::{
    check_move_parent, describe_keys, issue_count, move_request_body, resolve_issue_type,
    BulkOperation,
};
use crate::cli::atlassian::helpers::create_client;

/// Moves issues to another project, issue type or parent (mirrors the
/// `jira_move` MCP tool).
///
/// Runs as a Jira bulk move, which changes what a field edit cannot: the
/// project, or an issue type the edit screen rejects. Field values are kept,
/// statuses the destination workflow lacks go to its initial status, and
/// subtasks follow their parent.
#[derive(Parser)]
pub struct MoveCommand {
    /// The issues to move.
    #[command(flatten)]
    pub selection: IssueSelectionArgs,

    /// Destination project key.
    #[arg(long, value_name = "KEY")]
    pub project: String,

    /// Destination issue type, by name (any case) or ID, as the destination
    /// project offers it.
    #[arg(long = "type", value_name = "NAME|ID")]
    pub issue_type: String,

    /// Destination parent issue (key or ID). Required when the type is a
    /// subtask type; makes the issues children of an epic otherwise.
    #[arg(long, value_name = "KEY")]
    pub parent: Option<String>,

    /// Notification, wait, confirmation and dry-run flags.
    #[command(flatten)]
    pub write: BulkWriteArgs,
}

impl MoveCommand {
    /// Executes the move.
    pub async fn execute(self) -> Result<()> {
        let (client, _) = create_client()?;
        let mut reader = io::BufReader::new(io::stdin());
        self.run_with_io(
            &client,
            WaitPolicy::default(),
            &mut reader,
            &mut io::stdout(),
        )
        .await
    }

    pub(crate) async fn run_with_io(
        &self,
        client: &AtlassianClient,
        wait: WaitPolicy,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let keys = self.selection.resolve(client).await?;
        let types = client.get_project_all_issue_types(&self.project).await?;
        let issue_type = resolve_issue_type(&self.project, &self.issue_type, &types)?;
        check_move_parent(issue_type, self.parent.as_deref())?;
        let body = move_request_body(
            &keys,
            &self.project,
            &issue_type.id,
            self.parent.as_deref(),
            !self.write.no_notify,
        )?;
        let under = self
            .parent
            .as_deref()
            .map(|p| format!(" under {p}"))
            .unwrap_or_default();
        let submission = Submission {
            operation: BulkOperation::Move,
            summary: format!(
                "move {} ({}) to {} as {}{under}",
                issue_count(keys.len()),
                describe_keys(&keys),
                self.project,
                issue_type.name
            ),
            body,
        };
        submit_with_io(client, &submission, &self.write, wait, reader, writer).await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::cli::atlassian::jira::bulk::tests::{
        forced, mock_client, mount_task, run_out, selection, FAST,
    };
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn mount_project(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/DEST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "DEST",
                "issueTypes": [
                    {"id": "10113", "name": "Subtask", "subtask": true},
                    {"id": "10115", "name": "Story", "subtask": false},
                ],
            })))
            .mount(server)
            .await;
    }

    fn move_cmd(write: BulkWriteArgs) -> MoveCommand {
        MoveCommand {
            selection: selection(&["P-1", "P-2"]),
            project: "DEST".to_string(),
            issue_type: "story".to_string(),
            parent: None,
            write,
        }
    }

    #[tokio::test]
    async fn move_resolves_the_type_and_sends_the_mapping() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/move"))
            .and(body_json(serde_json::json!({
                "sendBulkNotification": true,
                "targetToSourcesMapping": {"DEST,10115": {
                    "inferClassificationDefaults": true,
                    "inferFieldDefaults": true,
                    "inferStatusDefaults": true,
                    "inferSubtaskTypeDefault": true,
                    "issueIdsOrKeys": ["P-1", "P-2"],
                }},
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = move_cmd(forced());
        let (result, out) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        result.unwrap();
        assert!(out.contains("Submitted bulk move task 77."), "{out}");
    }

    #[tokio::test]
    async fn move_prompt_names_the_destination_and_parent() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        let client = mock_client(&server.uri());
        let mut cmd = move_cmd(BulkWriteArgs::default());
        cmd.issue_type = "10113".to_string();
        cmd.parent = Some("DEST-5".to_string());
        let mut input = std::io::Cursor::new(b"\n".to_vec());
        let mut output = Vec::new();
        cmd.run_with_io(&client, FAST, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(
            out.contains("Move 2 issues (P-1, P-2) to DEST as Subtask under DEST-5? [y/N]"),
            "{out}"
        );
        assert!(out.contains("Cancelled."), "{out}");
    }

    #[tokio::test]
    async fn move_dry_run_shows_the_mapping_key() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        let client = mock_client(&server.uri());
        let mut cmd = move_cmd(BulkWriteArgs {
            dry_run: true,
            no_notify: true,
            ..BulkWriteArgs::default()
        });
        cmd.parent = Some("DEST-5".to_string());
        let (result, out) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        result.unwrap();
        assert!(
            out.starts_with("Would move 2 issues (P-1, P-2) to DEST as Story under DEST-5."),
            "{out}"
        );
        assert!(out.contains("\"DEST,10115,DEST-5\""), "{out}");
        assert!(out.contains("\"sendBulkNotification\": false"), "{out}");
    }

    #[tokio::test]
    async fn move_to_a_subtask_type_needs_a_parent() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        let client = mock_client(&server.uri());
        let mut cmd = move_cmd(forced());
        cmd.issue_type = "Subtask".to_string();
        let (result, out) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("is a subtask type"), "{err}");
        assert!(out.is_empty(), "{out}");
    }

    #[tokio::test]
    async fn move_with_an_unknown_type_lists_the_choices() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        let client = mock_client(&server.uri());
        let mut cmd = move_cmd(forced());
        cmd.issue_type = "Bug".to_string();
        let (result, _) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("\"Story\" (id: 10115)"), "{err}");
    }

    #[tokio::test]
    async fn move_wait_succeeds_when_every_issue_moved() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/move"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "78"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/queue/78"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "taskId": "78", "status": "COMPLETE", "progressPercent": 100,
                "totalIssueCount": 2, "processedAccessibleIssues": [1, 2],
                "failedAccessibleIssues": {}, "invalidOrInaccessibleIssueCount": 0,
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = move_cmd(BulkWriteArgs {
            wait: true,
            ..forced()
        });
        let (result, out) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        result.unwrap();
        assert!(
            out.ends_with("Bulk task 78: COMPLETE, 100% (2 of 2 issues processed).\n"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn execute_drives_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = MockServer::start().await;
        mount_project(&server).await;
        mount_task(&server, "move", "COMPLETE").await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        move_cmd(forced()).execute().await.unwrap();
    }
}
