//! CLI commands for Confluence long-running tasks, such as a page hierarchy
//! copy or an archive.

use std::io::{self, Write};

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::confluence_types::ConfluenceLongTask;
use crate::cli::atlassian::format::{
    write_listing, write_scalar_jsonl, JsonlSerialize, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::utils::terminal;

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
    /// Shows the progress or result of a long-running task, such as a page hierarchy copy or an archive (mirrors the `confluence_long_task_status` MCP tool).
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
    /// The task ID, as `confluence copy --recursive --no-wait` or `confluence
    /// archive --no-wait` printed it.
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
        write_listing(&task, &self.output, writer, || task_listing(&task))
    }
}

impl JsonlSerialize for ConfluenceLongTask {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

/// A task as text.
fn task_text(task: &ConfluenceLongTask) -> String {
    let state = task_state(task);
    let status = task
        .status
        .as_ref()
        .map(|status| format!(" ({})", terminal::line(status)))
        .unwrap_or_default();
    let mut text = format!(
        "Confluence task {}: {state}, {}%{status}.\n",
        task.id, task.percentage_complete
    );
    if let Some(root) = &task.destination_id {
        text.push_str(&format!("  New root page: {root}\n"));
    }
    if let Some(pages) = task.pages_to_copy {
        text.push_str(&format!("  Pages to copy: {pages}\n"));
    }
    for error in &task.errors {
        text.push_str(&format!("  Error: {}\n", terminal::line(error)));
    }
    text
}

/// Where a task stands, in a word.
fn task_state(task: &ConfluenceLongTask) -> &'static str {
    match (task.finished, task.successful) {
        (false, _) => "running",
        (true, true) => "finished",
        (true, false) => "failed",
    }
}

/// A task: [`task_text`] in `table`, and a row per field and per error in
/// `csv` and `plain`.
fn task_listing(task: &ConfluenceLongTask) -> Listing {
    let mut table = Table::fields([
        ("Task", task.id.clone()),
        ("State", task_state(task).to_string()),
        ("Percent complete", task.percentage_complete.to_string()),
    ]);
    let optional = [
        ("Status", task.status.clone()),
        ("New root page", task.destination_id.clone()),
        ("Pages to copy", task.pages_to_copy.map(|p| p.to_string())),
    ];
    for (name, value) in optional {
        if let Some(value) = value {
            table.push(vec![name.into(), value.into()]);
        }
    }
    for error in &task.errors {
        table.push(vec!["Error".into(), error.into()]);
    }
    Listing::new(table).text(task_text(task))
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
    fn task_listing_shows_a_row_per_field_and_error() {
        let task = ConfluenceLongTask {
            id: "777".to_string(),
            name: None,
            status: Some("STATUS_COPIED_PAGES".to_string()),
            finished: true,
            successful: false,
            percentage_complete: 100,
            elapsed_ms: None,
            destination_id: Some("900".to_string()),
            pages_to_copy: Some(3),
            messages: vec![],
            errors: vec!["Permission denied".to_string()],
        };
        assert_eq!(
            task_listing(&task).csv_view(),
            "FIELD,VALUE\r\nTask,777\r\nState,failed\r\nPercent complete,100\r\n\
             Status,STATUS_COPIED_PAGES\r\nNew root page,900\r\nPages to copy,3\r\n\
             Error,Permission denied\r\n"
        );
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
