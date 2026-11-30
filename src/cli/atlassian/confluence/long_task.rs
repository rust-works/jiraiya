//! CLI commands for Confluence long-running tasks, such as a page hierarchy
//! copy.

use std::io::{self, Write};

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::confluence_types::ConfluenceLongTask;
use crate::cli::atlassian::format::{write_scalar_jsonl, JsonlSerialize, OutputFormat};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::format::write_output;

/// Reads Confluence long-running tasks.
#[derive(Parser)]
pub struct LongTaskCommand {
    /// The long-task subcommand to execute.
    #[command(subcommand)]
    pub command: LongTaskSubcommands,
}

/// Long-task subcommands.
#[derive(Subcommand)]
pub enum LongTaskSubcommands {
    /// Shows the progress or result of a long-running task, such as a page hierarchy copy (mirrors the `confluence_long_task_status` MCP tool).
    Status(StatusCommand),
}

impl LongTaskCommand {
    /// Executes the long-task command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            LongTaskSubcommands::Status(cmd) => cmd.execute().await,
        }
    }
}

/// Shows the progress or result of a Confluence long-running task.
#[derive(Parser)]
pub struct StatusCommand {
    /// The task ID, as `confluence copy --recursive --no-wait` printed it.
    pub task_id: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl StatusCommand {
    /// Shows the task.
    pub async fn execute(self) -> Result<()> {
        let (client, _) = create_client()?;
        self.run_with_io(&ConfluenceApi::new(client), &mut io::stdout())
            .await
    }

    pub(crate) async fn run_with_io(
        &self,
        api: &ConfluenceApi,
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let task = api.get_long_task(&self.task_id).await?;
        if write_output(&task, &self.output, writer)? {
            return Ok(());
        }
        write_task(&task, writer)
    }
}

impl JsonlSerialize for ConfluenceLongTask {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

/// Writes a task as text.
fn write_task(task: &ConfluenceLongTask, writer: &mut (dyn Write + Send)) -> Result<()> {
    let state = match (task.finished, task.successful) {
        (false, _) => "running",
        (true, true) => "finished",
        (true, false) => "failed",
    };
    write!(
        writer,
        "Confluence task {}: {state}, {}%",
        task.id, task.percentage_complete
    )?;
    if let Some(status) = &task.status {
        write!(writer, " ({status})")?;
    }
    writeln!(writer, ".")?;
    if let Some(root) = &task.destination_id {
        writeln!(writer, "  New root page: {root}")?;
    }
    if let Some(pages) = task.pages_to_copy {
        writeln!(writer, "  Pages to copy: {pages}")?;
    }
    for error in &task.errors {
        writeln!(writer, "  Error: {error}")?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    use crate::atlassian::client::AtlassianClient;

    /// Runs `long-task status 777` with `output` against a server answering
    /// `body`.
    async fn status(body: serde_json::Value, output: OutputFormat) -> String {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/longtask/777"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let mut out = Vec::new();
        StatusCommand {
            task_id: "777".to_string(),
            output,
        }
        .run_with_io(&ConfluenceApi::new(client), &mut out)
        .await
        .unwrap();
        String::from_utf8(out).unwrap()
    }

    #[tokio::test]
    async fn status_writes_a_finished_copy() {
        let out = status(
            serde_json::json!({
                "id": "777", "finished": true, "successful": true, "percentageComplete": 100,
                "status": "STATUS_COPIED_PAGES",
                "additionalDetails": {"destinationId": "900", "totalPageNeedToCopy": 3}
            }),
            OutputFormat::Table,
        )
        .await;
        assert_eq!(
            out,
            "Confluence task 777: finished, 100% (STATUS_COPIED_PAGES).\n  New root page: \
             900\n  Pages to copy: 3\n"
        );
    }

    #[tokio::test]
    async fn status_writes_a_running_and_a_failed_task() {
        let out = status(
            serde_json::json!({"id": "777", "finished": false, "percentageComplete": 30}),
            OutputFormat::Table,
        )
        .await;
        assert_eq!(out, "Confluence task 777: running, 30%.\n");

        let out = status(
            serde_json::json!({
                "id": "777", "finished": true, "successful": false, "percentageComplete": 50,
                "errors": [{"translation": "Permission denied"}, "plain", {"code": 1}]
            }),
            OutputFormat::Table,
        )
        .await;
        assert_eq!(
            out,
            "Confluence task 777: failed, 50%.\n  Error: Permission denied\n  Error: plain\n  \
             Error: {\"code\":1}\n"
        );
    }

    #[test]
    fn write_task_reports_a_failed_write() {
        let task = ConfluenceLongTask {
            id: "777".to_string(),
            name: None,
            status: Some("STATUS_COPIED_PAGES".to_string()),
            finished: true,
            successful: true,
            percentage_complete: 100,
            elapsed_ms: None,
            destination_id: None,
            pages_to_copy: None,
            messages: vec![],
            errors: vec![],
        };
        let error =
            write_task(&task, &mut crate::test_support::failing_io::FailingWriter).unwrap_err();
        assert!(error.to_string().contains("simulated"), "{error}");
    }

    #[tokio::test]
    async fn status_writes_structured_output() {
        let body = serde_json::json!({
            "id": "777", "finished": true, "successful": true, "percentageComplete": 100
        });
        let out = status(body.clone(), OutputFormat::Jsonl).await;
        let json: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(json["id"], "777");
        assert_eq!(json["finished"], true);

        let out = status(body, OutputFormat::Yaml).await;
        assert!(out.contains("percentage_complete: 100"), "{out}");
    }
}
