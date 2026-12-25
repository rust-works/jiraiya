//! CLI command for deleting JIRA issues.

use std::io::{self, BufRead, Write};

use anyhow::Result;
use clap::Parser;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::error::with_subtask_delete_hint;
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::safe_writeln;

/// Deletes a JIRA issue.
#[derive(Parser)]
pub struct DeleteCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be deleted without deleting it. Reads the issue to
    /// name it and its sub-tasks.
    #[arg(long)]
    pub dry_run: bool,

    /// Deletes the issue's sub-tasks with it. Jira refuses to delete an issue
    /// that has sub-tasks without this.
    #[arg(long)]
    pub delete_subtasks: bool,
}

impl DeleteCommand {
    /// Executes the delete command.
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
        // What goes with the issue, for the closing line: its sub-tasks when
        // the issue was read, or "any sub-tasks" when `--force` skipped the
        // read (ADR-0007) and they were asked for.
        let deleted_with = if !self.force || self.dry_run {
            let issue = client
                .issue_delete_target(&self.key, self.delete_subtasks, "--delete-subtasks")
                .await?;
            let target = match &issue.subtasks {
                Some(subtasks) => format!(
                    "{} and its {}: {}",
                    issue.name, subtasks.count, subtasks.list
                ),
                None => issue.name.clone(),
            };
            let prompt = format!("Delete {target}? [y/N] ");
            let dry_run_message = format!("Would delete {target}.");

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
                GuardOutcome::Cancelled | GuardOutcome::DryRun => return Ok(()),
                GuardOutcome::Proceed => {}
            }
            // Read it again: a sub-task added while the question waited would
            // be deleted unshown (rust-works/jiraiya#727).
            client
                .recheck_issue_delete(&self.key, &issue)
                .await?
                .subtasks
                .map(|subtasks| format!("its {}", subtasks.count))
        } else {
            self.delete_subtasks.then(|| "any sub-tasks".to_string())
        };

        client
            .delete_issue(&self.key, self.delete_subtasks)
            .await
            .map_err(|e| {
                if self.delete_subtasks {
                    e
                } else {
                    with_subtask_delete_hint(e, &self.key, "--delete-subtasks")
                }
            })?;
        match deleted_with {
            Some(with) => safe_writeln!(writer, "Deleted {} and {with}.", self.key)?,
            None => safe_writeln!(writer, "Deleted {}.", self.key)?,
        }

        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "u@t.com", "tok").unwrap()
    }

    fn issue_body() -> serde_json::Value {
        serde_json::json!({
            "key": "PROJ-1",
            "fields": {"summary": "Fix the bug"},
        })
    }

    fn parent_body() -> serde_json::Value {
        serde_json::json!({
            "key": "PROJ-1",
            "fields": {
                "summary": "Parent",
                "subtasks": [
                    {"key": "PROJ-2", "fields": {"summary": "First"}},
                    {"key": "PROJ-3", "fields": {"summary": "Second"}},
                ],
            },
        })
    }

    async fn mount_parent(server: &MockServer, body: serde_json::Value) {
        mount_parent_reads(server, body, 1).await;
    }

    /// [`mount_parent`], answered `times`: twice for a delete that a question
    /// is answered `y` to.
    async fn mount_parent_reads(server: &MockServer, body: serde_json::Value, times: u64) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(query_param("fields", "summary,subtasks"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(times)
            .mount(server)
            .await;
    }

    /// Mounts a DELETE that must not be called.
    async fn forbid_delete(server: &MockServer) {
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(server)
            .await;
    }

    fn cmd(force: bool, dry_run: bool, delete_subtasks: bool) -> DeleteCommand {
        DeleteCommand {
            key: "PROJ-1".to_string(),
            force,
            dry_run,
            delete_subtasks,
        }
    }

    async fn run(cmd: DeleteCommand, server: &MockServer, input: &[u8]) -> (Result<()>, String) {
        let client = mock_client(&server.uri());
        let mut input = Cursor::new(input.to_vec());
        let mut output = Vec::<u8>::new();
        let result = cmd.execute_with_io(&client, &mut input, &mut output).await;
        (result, String::from_utf8(output).unwrap())
    }

    #[tokio::test]
    async fn dry_run_with_subtasks_and_no_flag_names_them_and_fails() {
        let server = MockServer::start().await;
        mount_parent(&server, parent_body()).await;
        forbid_delete(&server).await;

        let (result, out) = run(cmd(false, true, false), &server, b"").await;
        let msg = result.unwrap_err().to_string();
        assert_eq!(
            msg,
            "Not deleting PROJ-1 (Parent): it has 2 sub-tasks: PROJ-2 (First), \
             PROJ-3 (Second). Jira refuses to delete an issue with sub-tasks unless they are \
             deleted with it; pass --delete-subtasks to do that"
        );
        assert!(out.is_empty());
    }

    #[tokio::test]
    async fn prompt_with_subtasks_and_no_flag_fails_before_asking() {
        let server = MockServer::start().await;
        mount_parent(&server, parent_body()).await;
        forbid_delete(&server).await;

        let (result, out) = run(cmd(false, false, false), &server, b"y\n").await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("pass --delete-subtasks"));
        assert!(!out.contains("[y/N]"));
    }

    #[tokio::test]
    async fn dry_run_with_flag_names_the_subtasks() {
        let server = MockServer::start().await;
        mount_parent(&server, parent_body()).await;
        forbid_delete(&server).await;

        let (result, out) = run(cmd(true, true, true), &server, b"").await;
        result.unwrap();
        assert_eq!(
            out,
            "Would delete PROJ-1 (Parent) and its 2 sub-tasks: PROJ-2 (First), PROJ-3 (Second).\n"
        );
    }

    #[tokio::test]
    async fn prompt_with_flag_names_the_subtasks_and_sends_delete_subtasks() {
        let server = MockServer::start().await;
        mount_parent_reads(
            &server,
            serde_json::json!({
                "key": "PROJ-1",
                "fields": {
                    "summary": "Parent",
                    "subtasks": [{"key": "PROJ-2", "fields": {"summary": "Only"}}],
                },
            }),
            2,
        )
        .await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(query_param("deleteSubtasks", "true"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let (result, out) = run(cmd(false, false, true), &server, b"y\n").await;
        result.unwrap();
        assert_eq!(
            out,
            "Delete PROJ-1 (Parent) and its 1 sub-task: PROJ-2 (Only)? [y/N] \
             Deleted PROJ-1 and its 1 sub-task.\n"
        );
    }

    #[tokio::test]
    async fn flag_on_an_issue_without_subtasks_keeps_the_plain_wording() {
        let server = MockServer::start().await;
        mount_parent_reads(&server, issue_body(), 2).await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(query_param("deleteSubtasks", "true"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let (result, out) = run(cmd(false, false, true), &server, b"y\n").await;
        result.unwrap();
        assert_eq!(out, "Delete PROJ-1 (Fix the bug)? [y/N] Deleted PROJ-1.\n");
    }

    /// rust-works/jiraiya#727: a sub-task added while the question waited
    /// would be deleted unshown, with or without the flag's list.
    #[tokio::test]
    async fn a_subtask_added_while_asked_is_not_deleted() {
        for delete_subtasks in [true, false] {
            let server = MockServer::start().await;
            crate::test_support::mount_changed_target(
                &server,
                "/rest/api/3/issue/PROJ-1",
                issue_body(),
                serde_json::json!({
                    "key": "PROJ-1",
                    "fields": {
                        "summary": "Fix the bug",
                        "subtasks": [{"key": "PROJ-9", "fields": {"summary": "Late"}}],
                    },
                }),
            )
            .await;
            forbid_delete(&server).await;

            let (result, out) = run(cmd(false, false, delete_subtasks), &server, b"y\n").await;

            let err = result.unwrap_err().to_string();
            assert!(
                err.starts_with(
                    "PROJ-1 was not deleted: while you were asked, a sub-task was added: \
                     PROJ-9 (Late)."
                ),
                "{err}"
            );
            assert_eq!(out, "Delete PROJ-1 (Fix the bug)? [y/N] ");
        }
    }

    /// The closing line counts the sub-tasks there were to delete.
    #[tokio::test]
    async fn a_subtask_gone_while_asked_is_not_counted() {
        let server = MockServer::start().await;
        crate::test_support::mount_changed_target(
            &server,
            "/rest/api/3/issue/PROJ-1",
            parent_body(),
            serde_json::json!({
                "key": "PROJ-1",
                "fields": {
                    "summary": "Parent",
                    "subtasks": [{"key": "PROJ-3", "fields": {"summary": "Second"}}],
                },
            }),
        )
        .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let (result, out) = run(cmd(false, false, true), &server, b"y\n").await;

        result.unwrap();
        assert!(
            out.ends_with("Deleted PROJ-1 and its 1 sub-task.\n"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn force_without_flag_explains_a_refusal() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(400).set_body_string(
                r#"{"errorMessages":["An issue cannot be deleted if it has one or more subtasks."]}"#,
            ))
            .expect(1)
            .mount(&server)
            .await;

        let (result, _) = run(cmd(true, false, false), &server, b"").await;
        let msg = format!("{:#}", result.unwrap_err());
        assert!(msg.starts_with(
            "Jira refused to delete PROJ-1. If it has sub-tasks, pass --delete-subtasks"
        ));
        assert!(msg.contains("HTTP 400"));
    }

    #[tokio::test]
    async fn force_with_flag_says_sub_tasks_may_have_gone_too() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(query_param("deleteSubtasks", "true"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let (result, out) = run(cmd(true, false, true), &server, b"").await;
        result.unwrap();
        assert_eq!(out, "Deleted PROJ-1 and any sub-tasks.\n");
    }

    #[tokio::test]
    async fn force_with_flag_sends_delete_subtasks_and_keeps_errors_plain() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(query_param("deleteSubtasks", "true"))
            .respond_with(ResponseTemplate::new(400).set_body_string("Bad"))
            .expect(1)
            .mount(&server)
            .await;

        let (result, _) = run(cmd(true, false, true), &server, b"").await;
        let msg = format!("{:#}", result.unwrap_err());
        assert!(msg.contains("HTTP 400"));
        assert!(!msg.contains("pass --delete-subtasks"));
    }

    #[test]
    fn delete_command_struct_fields() {
        let cmd = DeleteCommand {
            key: "PROJ-42".to_string(),
            force: false,
            dry_run: false,
            delete_subtasks: false,
        };
        assert_eq!(cmd.key, "PROJ-42");
        assert!(!cmd.force);
        assert!(!cmd.dry_run);
    }

    #[test]
    fn delete_command_force_mode() {
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            force: true,
            dry_run: false,
            delete_subtasks: false,
        };
        assert!(cmd.force);
    }

    #[test]
    fn delete_command_dry_run_mode() {
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            force: false,
            dry_run: true,
            delete_subtasks: false,
        };
        assert!(cmd.dry_run);
    }

    #[tokio::test]
    async fn execute_with_force_skips_lookup_and_calls_delete() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            force: true,
            dry_run: false,
            delete_subtasks: false,
        };
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Deleted PROJ-1."));
    }

    #[tokio::test]
    async fn execute_with_dry_run_does_not_call_delete() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_body()))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            force: false,
            dry_run: true,
            delete_subtasks: false,
        };
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Would delete PROJ-1 (Fix the bug)."));
        assert!(!out.contains("Deleted PROJ-1."));
    }

    #[tokio::test]
    async fn execute_with_prompt_yes_calls_delete() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_body()))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            force: false,
            dry_run: false,
            delete_subtasks: false,
        };
        let mut input = Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Delete PROJ-1 (Fix the bug)?"));
        assert!(out.contains("Deleted PROJ-1."));
    }

    #[tokio::test]
    async fn execute_with_prompt_no_does_not_call_delete() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_body()))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            force: false,
            dry_run: false,
            delete_subtasks: false,
        };
        let mut input = Cursor::new(b"n\n".to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Cancelled."));
        assert!(!out.contains("Deleted PROJ-1."));
    }

    #[tokio::test]
    async fn execute_with_force_propagates_api_error() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            force: true,
            dry_run: false,
            delete_subtasks: false,
        };
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        let err = cmd
            .execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn execute_lookup_error_aborts_before_prompt() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            force: false,
            dry_run: false,
            delete_subtasks: false,
        };
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        let err = cmd
            .execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    /// Force-mode + a writer that fails on first write covers the `?`
    /// propagation on the post-API-success writeln.
    #[tokio::test]
    async fn execute_with_force_propagates_writeln_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            force: true,
            dry_run: false,
            delete_subtasks: false,
        };
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut writer = FailingWriter;
        let err = cmd
            .execute_with_io(&client, &mut input, &mut writer)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    /// Dry-run with a failing writer covers the `?` propagation on the
    /// guard_destructive_with_io call (its writeln returns Err).
    #[tokio::test]
    async fn execute_dry_run_propagates_guard_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_body()))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            force: false,
            dry_run: true,
            delete_subtasks: false,
        };
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut writer = FailingWriter;
        let err = cmd
            .execute_with_io(&client, &mut input, &mut writer)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    /// End-to-end exercise of the public `execute()` wrapper, covering
    /// `create_client()` env-var loading and the stdin/stdout setup.
    /// `--force` skips the prompt, so stdin is not read.
    #[tokio::test]
    async fn execute_with_force_drives_create_client_and_calls_delete() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let cmd = DeleteCommand {
            key: "PROJ-1".to_string(),
            force: true,
            dry_run: false,
            delete_subtasks: false,
        };
        cmd.execute().await.unwrap();
    }
}
