//! CLI commands for Confluence tasks (action items).

use std::io::{self, Write};

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::confluence_task::{
    ConfluenceTask, TaskPage, TaskQuery, TaskStatus, TaskStatusChange,
};
use crate::cli::atlassian::format::OutputFormat;
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::format::write_output;

/// Lists, completes and reopens Confluence tasks.
#[derive(Parser)]
pub struct TaskCommand {
    /// The task subcommand to execute.
    #[command(subcommand)]
    pub command: TaskSubcommands,
}

/// Task subcommands.
#[derive(Subcommand)]
pub enum TaskSubcommands {
    /// Lists the tasks you can view, filtered by status, people, place and dates (mirrors the `confluence_task_list` MCP tool).
    List(Box<ListCommand>),
    /// Shows one task (mirrors the `confluence_task_get` MCP tool).
    Get(GetCommand),
    /// Marks a task complete (mirrors `confluence_task_update` with `status: complete`).
    ///
    /// A change adds a version to the containing page, so a copy of the page
    /// read earlier no longer matches its version. Nothing is sent when the
    /// task is already complete.
    Complete(StatusCommand),
    /// Reopens a completed task (mirrors `confluence_task_update` with `status: incomplete`).
    ///
    /// A change adds a version to the containing page, so a copy of the page
    /// read earlier no longer matches its version. Nothing is sent when the
    /// task is already incomplete.
    Reopen(StatusCommand),
}

impl TaskCommand {
    /// Executes the task command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            TaskSubcommands::List(cmd) => cmd.execute().await,
            TaskSubcommands::Get(cmd) => cmd.execute().await,
            TaskSubcommands::Complete(cmd) => cmd.set(TaskStatus::Complete).await,
            TaskSubcommands::Reopen(cmd) => cmd.set(TaskStatus::Incomplete).await,
        }
    }
}

/// Lists Confluence tasks.
///
/// Dates are ISO 8601: a date alone (`2026-12-31`) is a whole UTC day, and a
/// timestamp without an offset is in UTC. Every range is inclusive.
#[derive(Parser)]
pub struct ListCommand {
    /// Only tasks with this status.
    #[arg(long, value_enum)]
    pub status: Option<TaskStatus>,

    /// Only tasks assigned to this account ID, or `me`.
    #[arg(long)]
    pub assignee: Option<String>,

    /// Only tasks created by this account ID, or `me`.
    #[arg(long)]
    pub created_by: Option<String>,

    /// Only tasks completed by this account ID, or `me`.
    #[arg(long)]
    pub completed_by: Option<String>,

    /// Only tasks in the space with this key (e.g. `ENG`). Also takes a URL in the space.
    #[arg(long, value_parser = pasted_url::space_key)]
    pub space: Option<String>,

    /// Only tasks on this page ID. Also takes its URL.
    #[arg(long, value_parser = pasted_url::page_id)]
    pub page: Option<String>,

    /// Only tasks on this blog post ID. Also takes the blog post's URL.
    #[arg(long, value_parser = pasted_url::blog_post_id)]
    pub blog_post: Option<String>,

    /// Only tasks due on or after this date or timestamp.
    #[arg(long)]
    pub due_from: Option<String>,

    /// Only tasks due on or before this date or timestamp.
    #[arg(long)]
    pub due_to: Option<String>,

    /// Only tasks created on or after this date or timestamp.
    #[arg(long)]
    pub created_from: Option<String>,

    /// Only tasks created on or before this date or timestamp.
    #[arg(long)]
    pub created_to: Option<String>,

    /// Only tasks completed on or after this date or timestamp.
    #[arg(long)]
    pub completed_from: Option<String>,

    /// Only tasks completed on or before this date or timestamp.
    #[arg(long)]
    pub completed_to: Option<String>,

    /// Pagination cursor (printed as `Next page: --cursor ...` by a previous call).
    #[arg(long)]
    pub cursor: Option<String>,

    /// Maximum number of tasks to return per page (1-250), 0 for every task.
    #[arg(long, default_value_t = 25)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// The filters as a [`TaskQuery`].
    fn query(&self) -> TaskQuery {
        TaskQuery {
            status: self.status,
            assignee: self.assignee.clone(),
            created_by: self.created_by.clone(),
            completed_by: self.completed_by.clone(),
            space: self.space.clone(),
            page_id: self.page.clone(),
            blog_post_id: self.blog_post.clone(),
            due_from: self.due_from.clone(),
            due_to: self.due_to.clone(),
            created_from: self.created_from.clone(),
            created_to: self.created_to.clone(),
            completed_from: self.completed_from.clone(),
            completed_to: self.completed_to.clone(),
        }
    }

    /// Executes the list command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        run_list(&api, &self, &mut io::stdout()).await
    }
}

/// Resolves the filters, fetches one page of tasks and writes it.
async fn run_list(
    api: &ConfluenceApi,
    cmd: &ListCommand,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let filter = api.resolve_task_query(&cmd.query()).await?;
    let page = api
        .list_tasks(&filter, cmd.cursor.as_deref(), cmd.limit)
        .await?;
    if write_output(&page, &cmd.output, out)? {
        return Ok(());
    }
    write_task_table(&page, out)
}

/// Writes tasks as a table, the free-text column last.
fn write_task_table(page: &TaskPage, out: &mut (dyn Write + Send)) -> Result<()> {
    if page.results.is_empty() {
        writeln!(out, "No tasks found.")?;
        return Ok(());
    }

    const HEADERS: [&str; 6] = ["ID", "STATUS", "DUE", "ASSIGNEE", "CONTAINER", "TEXT"];
    let rows: Vec<[String; 6]> = page
        .results
        .iter()
        .map(|t| {
            [
                t.id.clone(),
                t.status.clone(),
                t.due_at.clone().unwrap_or_else(|| "-".to_string()),
                t.assigned_to.clone().unwrap_or_else(|| "-".to_string()),
                t.container(),
                t.text.clone(),
            ]
        })
        .collect();
    let mut widths = HEADERS.map(str::len);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let write_row = |out: &mut (dyn Write + Send), cells: [&str; 6]| -> io::Result<()> {
        let mut line = String::new();
        for (cell, width) in cells.iter().zip(widths).take(5) {
            line.push_str(&format!("{cell:<width$}  "));
        }
        line.push_str(cells[5]);
        writeln!(out, "{}", line.trim_end())
    };

    write_row(out, HEADERS)?;
    let rules = widths.map(|width| "-".repeat(width));
    write_row(
        out,
        [
            &rules[0], &rules[1], &rules[2], &rules[3], &rules[4], "----",
        ],
    )?;
    for row in &rows {
        write_row(out, [&row[0], &row[1], &row[2], &row[3], &row[4], &row[5]])?;
    }

    if let Some(cursor) = &page.next_cursor {
        writeln!(out)?;
        writeln!(out, "Next page: --cursor {cursor}")?;
    }
    Ok(())
}

/// Shows one Confluence task.
#[derive(Parser)]
pub struct GetCommand {
    /// Task ID (the `ID` column of `task list`).
    pub id: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl GetCommand {
    /// Executes the get command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        run_get(&api, &self.id, &self.output, &mut io::stdout()).await
    }
}

/// Fetches one task and writes it.
async fn run_get(
    api: &ConfluenceApi,
    id: &str,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let task = api.get_task(id).await?;
    if write_output(&task, output, out)? {
        return Ok(());
    }
    write_task_fields(&task, out)
}

/// Writes one task as `Field: value` lines, skipping fields it lacks.
fn write_task_fields(task: &ConfluenceTask, out: &mut (dyn Write + Send)) -> Result<()> {
    let fields = [
        ("ID", Some(task.id.as_str())),
        ("Status", Some(task.status.as_str())),
        ("Text", Some(task.text.as_str())),
        ("Space", task.space_id.as_deref()),
        ("Page", task.page_id.as_deref()),
        ("Blog post", task.blog_post_id.as_deref()),
        ("Local ID", task.local_id.as_deref()),
        ("Assignee", task.assigned_to.as_deref()),
        ("Due", task.due_at.as_deref()),
        ("Created by", task.created_by.as_deref()),
        ("Created", task.created_at.as_deref()),
        ("Completed by", task.completed_by.as_deref()),
        ("Completed", task.completed_at.as_deref()),
        ("Updated", task.updated_at.as_deref()),
    ];
    for (name, value) in fields {
        if let Some(value) = value {
            writeln!(out, "{name}: {value}")?;
        }
    }
    Ok(())
}

/// Completes or reopens one task.
#[derive(Parser)]
pub struct StatusCommand {
    /// Task ID (the `ID` column of `task list`).
    pub id: String,
}

impl StatusCommand {
    /// Sets the task to `status`.
    async fn set(self, status: TaskStatus) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        run_set_status(&api, &self.id, status, &mut io::stdout()).await
    }
}

/// Sets a task's status and reports what happened.
async fn run_set_status(
    api: &ConfluenceApi,
    id: &str,
    status: TaskStatus,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let change = api.set_task_status(id, status).await?;
    writeln!(out, "{}", status_message(&change, status))?;
    Ok(())
}

/// The line reporting a status change.
fn status_message(change: &TaskStatusChange, status: TaskStatus) -> String {
    let task = &change.task;
    let place = match task.container().as_str() {
        "-" => String::new(),
        container => format!(" on {container}"),
    };
    match (change.changed, status) {
        (true, TaskStatus::Complete) => format!("Completed task {}{place}.", task.id),
        (true, TaskStatus::Incomplete) => format!("Reopened task {}{place}.", task.id),
        (false, status) => format!(
            "Task {}{place} is already {}; nothing changed.",
            task.id,
            status.as_str()
        ),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_json, method, path, query_param};

    fn task_json(id: &str, status: &str) -> serde_json::Value {
        let body = serde_json::json!({
            "type": "doc", "version": 1,
            "content": [{"type": "paragraph", "content": [
                {"type": "text", "text": "Review "},
                {"type": "mention", "attrs": {"id": "acc-1", "text": "@Alice"}}
            ]}]
        })
        .to_string();
        serde_json::json!({
            "id": id,
            "localId": "t1",
            "status": status,
            "spaceId": "100",
            "pageId": "200",
            "assignedTo": "acc-1",
            "dueAt": "2026-12-30T13:00:00.000Z",
            "createdBy": "acc-2",
            "body": {"atlas_doc_format": {"value": body}}
        })
    }

    async fn api() -> (wiremock::MockServer, ConfluenceApi) {
        let server = wiremock::MockServer::start().await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        (server, ConfluenceApi::new(client))
    }

    fn list_command(output: OutputFormat) -> ListCommand {
        ListCommand {
            status: None,
            assignee: None,
            created_by: None,
            completed_by: None,
            space: None,
            page: None,
            blog_post: None,
            due_from: None,
            due_to: None,
            created_from: None,
            created_to: None,
            completed_from: None,
            completed_to: None,
            cursor: None,
            limit: 25,
            output,
        }
    }

    async fn run_list_to_string(api: &ConfluenceApi, cmd: &ListCommand) -> Result<String> {
        let mut out = Vec::new();
        run_list(api, cmd, &mut out).await?;
        Ok(String::from_utf8(out).unwrap())
    }

    #[tokio::test]
    async fn list_translates_the_space_key_me_and_dates() {
        let (server, api) = api().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/rest/api/user/current"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"accountId": "acc-me", "displayName": "Me"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .and(query_param("keys", "ENG"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "100", "key": "ENG"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/tasks"))
            .and(query_param("status", "incomplete"))
            .and(query_param("assigned-to", "acc-me"))
            .and(query_param("space-id", "100"))
            .and(query_param("page-id", "200"))
            .and(query_param("due-at-to", "1798761599999"))
            .and(query_param("limit", "5"))
            .and(query_param("cursor", "c1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [task_json("301", "incomplete")],
                    "_links": {"next": "/wiki/api/v2/tasks?cursor=c2"}
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let mut cmd = list_command(OutputFormat::Table);
        cmd.status = Some(TaskStatus::Incomplete);
        cmd.assignee = Some("me".to_string());
        cmd.space = Some("ENG".to_string());
        cmd.page = Some("200".to_string());
        cmd.due_to = Some("2026-12-31".to_string());
        cmd.cursor = Some("c1".to_string());
        cmd.limit = 5;
        let out = run_list_to_string(&api, &cmd).await.unwrap();
        assert_eq!(
            out,
            "ID   STATUS      DUE                       ASSIGNEE  CONTAINER  TEXT\n\
             ---  ----------  ------------------------  --------  ---------  ----\n\
             301  incomplete  2026-12-30T13:00:00.000Z  acc-1     page 200   Review @Alice\n\
             \n\
             Next page: --cursor c2\n"
        );
    }

    #[tokio::test]
    async fn list_writes_machine_readable_output() {
        let (server, api) = api().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/tasks"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [task_json("301", "complete")]})),
            )
            .mount(&server)
            .await;
        let out = run_list_to_string(&api, &list_command(OutputFormat::Jsonl))
            .await
            .unwrap();
        let line: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(line["id"], "301");
        assert_eq!(line["status"], "complete");
        assert_eq!(line["text"], "Review @Alice");
        assert_eq!(line["pageId"], "200");
    }

    #[tokio::test]
    async fn list_says_when_nothing_matches() {
        let (server, api) = api().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/tasks"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;
        let out = run_list_to_string(&api, &list_command(OutputFormat::Table))
            .await
            .unwrap();
        assert_eq!(out, "No tasks found.\n");
    }

    #[tokio::test]
    async fn list_rejects_a_bad_date_without_a_request() {
        let (server, api) = api().await;
        let mut cmd = list_command(OutputFormat::Table);
        cmd.due_from = Some("soon".to_string());
        let err = run_list_to_string(&api, &cmd).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("Invalid due-from date"),
            "{err:#}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn get_writes_the_fields_it_has() {
        let (server, api) = api().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/tasks/301"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(task_json("301", "incomplete")),
            )
            .expect(1)
            .mount(&server)
            .await;
        let mut out = Vec::new();
        run_get(&api, "301", &OutputFormat::Table, &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "ID: 301\nStatus: incomplete\nText: Review @Alice\nSpace: 100\nPage: 200\n\
             Local ID: t1\nAssignee: acc-1\nDue: 2026-12-30T13:00:00.000Z\nCreated by: acc-2\n"
        );
    }

    #[tokio::test]
    async fn get_writes_json() {
        let (server, api) = api().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/tasks/301"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(task_json("301", "incomplete")),
            )
            .mount(&server)
            .await;
        let mut out = Vec::new();
        run_get(&api, "301", &OutputFormat::Json, &mut out)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(json["localId"], "t1");
    }

    async fn mount_task(server: &wiremock::MockServer, status: &str) {
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/tasks/301"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(task_json("301", status)),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn complete_sends_the_status_and_reports_it() {
        let (server, api) = api().await;
        mount_task(&server, "incomplete").await;
        wiremock::Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/tasks/301"))
            .and(body_json(serde_json::json!({"status": "complete"})))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(task_json("301", "complete")),
            )
            .expect(1)
            .mount(&server)
            .await;
        let mut out = Vec::new();
        run_set_status(&api, "301", TaskStatus::Complete, &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Completed task 301 on page 200.\n"
        );
    }

    #[tokio::test]
    async fn reopen_sends_the_status_and_reports_it() {
        let (server, api) = api().await;
        mount_task(&server, "complete").await;
        wiremock::Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/tasks/301"))
            .and(body_json(serde_json::json!({"status": "incomplete"})))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(task_json("301", "incomplete")),
            )
            .expect(1)
            .mount(&server)
            .await;
        let mut out = Vec::new();
        run_set_status(&api, "301", TaskStatus::Incomplete, &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Reopened task 301 on page 200.\n"
        );
    }

    #[tokio::test]
    async fn an_unchanged_status_sends_no_update() {
        let (server, api) = api().await;
        mount_task(&server, "complete").await;
        wiremock::Mock::given(method("PUT"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let mut out = Vec::new();
        run_set_status(&api, "301", TaskStatus::Complete, &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Task 301 on page 200 is already complete; nothing changed.\n"
        );
    }

    #[test]
    fn status_message_without_a_container() {
        let change = TaskStatusChange {
            task: ConfluenceTask {
                id: "7".to_string(),
                local_id: None,
                status: "complete".to_string(),
                text: String::new(),
                space_id: None,
                page_id: None,
                blog_post_id: None,
                assigned_to: None,
                due_at: None,
                created_by: None,
                created_at: None,
                completed_by: None,
                completed_at: None,
                updated_at: None,
            },
            changed: true,
        };
        assert_eq!(
            status_message(&change, TaskStatus::Complete),
            "Completed task 7."
        );
    }

    // ── execute() end-to-end (drives create_client + dispatch) ──

    #[tokio::test]
    async fn execute_dispatches_every_subcommand() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/tasks"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(method("GET"))
            .and(path("/wiki/api/v2/tasks/301"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(task_json("301", "incomplete")),
            )
            .expect(3)
            .mount(&server)
            .await;
        wiremock::Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/tasks/301"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(task_json("301", "complete")),
            )
            .expect(1)
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");

        for command in [
            TaskSubcommands::List(Box::new(list_command(OutputFormat::Table))),
            TaskSubcommands::Get(GetCommand {
                id: "301".to_string(),
                output: OutputFormat::Yaml,
            }),
            TaskSubcommands::Complete(StatusCommand {
                id: "301".to_string(),
            }),
            // Already incomplete, so this sends no update.
            TaskSubcommands::Reopen(StatusCommand {
                id: "301".to_string(),
            }),
        ] {
            TaskCommand { command }.execute().await.unwrap();
        }
    }
}
