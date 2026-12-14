//! MCP tool handlers that archive and unarchive JIRA issues, follow the tasks
//! Jira runs for that, and export the archived issues. Archiving a project is
//! in [`super::jira_project_tools`].
//!
//! Each tool builds a client with `create_client` and delegates to a `*_yaml`
//! helper, which takes the client directly so tests can point it at a
//! `wiremock` server.

use anyhow::{bail, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::{Deserialize, Serialize};

use super::cancel::{tool_error_or_cancelled, TaskCall};
use super::dry_run::dry_run_outcome_yaml;
use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::write_result;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_archive::{
    ArchiveAction, ArchiveFailure, ArchiveTask, ArchivedExportSubmitted, ArchivedIssueFilters,
    IssueArchiveReport, EXPORT_DELIVERY,
};
use crate::cli::atlassian::helpers::create_client;

/// Parameters for the `jira_archive` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ArchiveParams {
    /// Issue keys or IDs to archive (at most 1,000). Give `keys` or `jql`, not
    /// both.
    #[serde(default)]
    pub keys: Option<Vec<String>>,
    /// A JQL query selecting the issues to archive (at most 100,000).
    #[serde(default)]
    pub jql: Option<String>,
    /// The `issue_count` a `dry_run` of this `jql` returned. Required with
    /// `jql`: the call is refused if the query now matches another number.
    /// Only the number is compared, not which issues match.
    #[serde(default)]
    pub expected_issue_count: Option<u64>,
    /// Must be `true` to authorise archiving. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return what would be archived, and the request, without sending it.
    /// Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_unarchive` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct UnarchiveParams {
    /// Issue keys or IDs to unarchive (at most 1,000).
    pub keys: Vec<String>,
    /// Must be `true` to authorise unarchiving. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent without sending it. Defaults to
    /// `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_archive_status` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ArchiveStatusParams {
    /// The `task_id` that `jira_archive` (by `jql`) or `jira_export_archived`
    /// returned.
    pub task_id: String,
}

/// Parameters for the `jira_export_archived` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ExportArchivedParams {
    /// Only issues of these projects, by key. Omit to not filter.
    #[serde(default)]
    pub projects: Option<Vec<String>>,
    /// Only issues archived by these users, by account ID.
    #[serde(default)]
    pub archived_by: Option<Vec<String>>,
    /// Only issues reported by these users, by account ID.
    #[serde(default)]
    pub reporters: Option<Vec<String>>,
    /// Only issues of these types, by issue type ID.
    #[serde(default)]
    pub issue_types: Option<Vec<String>>,
    /// Only issues archived after this date (`YYYY-MM-DD`). Needs
    /// `archived_before`.
    #[serde(default)]
    pub archived_after: Option<String>,
    /// Only issues archived before this date (`YYYY-MM-DD`). Needs
    /// `archived_after`.
    #[serde(default)]
    pub archived_before: Option<String>,
    /// Must be `true` to authorise the export. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Return the request that would be sent without sending it. Defaults to
    /// `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Refuses a write without `confirm: true`, unless it is a dry run.
fn require_confirm(what: &str, confirm: bool, dry_run: bool) -> Result<()> {
    if confirm || dry_run {
        return Ok(());
    }
    bail!(
        "Refusing to {what}: pass `confirm: true` to authorise it, or `dry_run: true` to \
         preview it."
    )
}

/// Refuses the arguments of `jira_archive` that could not go ahead, before any
/// request.
fn check_archive_params(params: &ArchiveParams) -> Result<()> {
    if params.jql.as_deref().is_some_and(|q| q.trim().is_empty()) {
        bail!("The `jql` query is blank, so nothing was sent");
    }
    match (&params.keys, &params.jql) {
        (Some(_), Some(_)) => bail!("Pass `keys` or `jql`, not both"),
        (None, None) => bail!("Name the issues: pass `keys` or `jql`"),
        (Some(_), None) if params.expected_issue_count.is_some() => {
            bail!("`expected_issue_count` goes with `jql`")
        }
        _ => {}
    }
    require_confirm("archive issues", params.confirm, params.dry_run)?;
    if params.jql.is_some() && params.expected_issue_count.is_none() && !params.dry_run {
        bail!(
            "Refusing to archive by `jql` without `expected_issue_count`: run the call with \
             `dry_run: true` first and pass the `issue_count` it returns, so that nothing is \
             archived when the number of matches has changed since (which issues match is not \
             compared)."
        );
    }
    Ok(())
}

/// What an archive or unarchive by key answers. `status` and `problem` come
/// first, so a long list of failures cannot cut them off.
#[derive(Serialize)]
struct ByKeyAnswer<'a> {
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    problem: Option<String>,
    requested: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated: Option<u64>,
    #[serde(skip_serializing_if = "<[ArchiveFailure]>::is_empty")]
    failures: &'a [ArchiveFailure],
}

/// `report` as the answer to a request naming `requested` issues.
fn by_key_yaml(
    action: ArchiveAction,
    requested: usize,
    report: &IssueArchiveReport,
) -> Result<String> {
    let problem = report.problem(action, Some(requested));
    let status = match (&problem, report.updated) {
        (None, _) => "ok",
        (Some(_), None) => "unknown",
        (Some(_), Some(0)) => "failed",
        (Some(_), Some(_)) => "partial",
    };
    Ok(serde_norway::to_string(&ByKeyAnswer {
        status,
        problem,
        requested,
        updated: report.updated,
        failures: &report.failures,
    })?)
}

/// Archives or unarchives `keys`, or with `dry_run` shows how.
async fn by_key(
    client: &AtlassianClient,
    action: ArchiveAction,
    keys: &[String],
    dry_run: bool,
) -> Result<String> {
    let plan = client.plan_issue_archive(action, keys)?;
    if dry_run {
        return dry_run_outcome_yaml(
            format!("Would {}.", plan.summary()),
            "PUT",
            plan.path,
            Some(plan.body),
        );
    }
    let report = client.send_issue_archive(&plan).await?;
    by_key_yaml(action, plan.keys.len(), &report)
}

/// What the dry run of an archive by query answers.
#[derive(Serialize)]
struct JqlPreview {
    dry_run: bool,
    issue_count: u64,
    outcome: String,
    method: &'static str,
    path: String,
    body: serde_json::Value,
}

/// What starting an archive by query answers.
#[derive(Serialize)]
struct Started {
    status: &'static str,
    task_id: String,
    note: &'static str,
}

pub(crate) async fn archive_yaml(
    client: &AtlassianClient,
    params: &ArchiveParams,
) -> Result<String> {
    check_archive_params(params)?;
    let Some(jql) = params.jql.as_deref() else {
        let keys = params.keys.as_deref().unwrap_or_default();
        return by_key(client, ArchiveAction::Archive, keys, params.dry_run).await;
    };
    let plan = TaskCall::current()
        .read_before_submitting(client.plan_jql_archive(jql, false))
        .await?;
    if params.dry_run {
        return Ok(serde_norway::to_string(&JqlPreview {
            dry_run: true,
            issue_count: plan.count,
            outcome: format!("Would archive them. {}", plan.reach()),
            method: "POST",
            path: plan.path,
            body: plan.body,
        })?);
    }
    if params.expected_issue_count != Some(plan.count) {
        bail!(
            "Nothing was archived: the query now matches about {} issues, not the \
             `expected_issue_count` given. Run it with `dry_run: true` again and check what it \
             reaches.",
            plan.count
        );
    }
    let submitted = client.send_jql_archive(&plan).await?;
    Ok(serde_norway::to_string(&Started {
        status: "submitted",
        task_id: submitted.task_id,
        note: "Nothing is reported as archived yet; check with `jira_archive_status`.",
    })?)
}

pub(crate) async fn unarchive_yaml(
    client: &AtlassianClient,
    params: &UnarchiveParams,
) -> Result<String> {
    require_confirm("unarchive issues", params.confirm, params.dry_run)?;
    by_key(
        client,
        ArchiveAction::Unarchive,
        &params.keys,
        params.dry_run,
    )
    .await
}

/// What `jira_archive_status` answers.
#[derive(Serialize)]
struct StatusAnswer {
    #[serde(skip_serializing_if = "Option::is_none")]
    problem: Option<String>,
    #[serde(flatten)]
    task: ArchiveTask,
}

pub(crate) async fn archive_status_yaml(
    client: &AtlassianClient,
    params: &ArchiveStatusParams,
) -> Result<String> {
    let task = client.archive_task(&params.task_id).await?;
    Ok(serde_norway::to_string(&StatusAnswer {
        problem: task.problem(),
        task,
    })?)
}

/// What asking for an export answers.
#[derive(Serialize)]
struct ExportAnswer {
    status: &'static str,
    file_written: bool,
    delivery: &'static str,
    #[serde(flatten)]
    export: ArchivedExportSubmitted,
}

pub(crate) async fn export_archived_yaml(
    client: &AtlassianClient,
    params: &ExportArchivedParams,
) -> Result<String> {
    require_confirm("export archived issues", params.confirm, params.dry_run)?;
    let plan = client.plan_archived_export(&ArchivedIssueFilters {
        projects: params.projects.clone(),
        archived_by: params.archived_by.clone(),
        reporters: params.reporters.clone(),
        issue_types: params.issue_types.clone(),
        archived_after: params.archived_after.clone(),
        archived_before: params.archived_before.clone(),
    })?;
    if params.dry_run {
        return dry_run_outcome_yaml(
            format!(
                "Would {}. Jira would email the file to the account jiraiya signs in as.",
                plan.summary()
            ),
            "PUT",
            plan.path,
            Some(plan.body),
        );
    }
    let export = client.send_archived_export(&plan).await?;
    Ok(serde_norway::to_string(&ExportAnswer {
        status: "submitted",
        file_written: false,
        delivery: EXPORT_DELIVERY,
        export,
    })?)
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_archive_tool_router` fn.
#[tool_router(router = jira_archive_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: archive issues.
    #[tool(
        description = "Archive JIRA issues, which hides them from search and boards until \
                       `jira_unarchive` brings them back; their sub-tasks go with them. Pass \
                       `keys` (at most 1,000) or `jql` (at most 100,000). Ask the user before \
                       archiving. Requires `confirm: true`. With `jql`, first call with \
                       `dry_run: true`, show the user what it reaches, then pass the \
                       `issue_count` it returns as `expected_issue_count`; only that number \
                       is compared, so a different set of the same size is not detected. By \
                       `keys`, returns \
                       YAML `{status, problem, requested, updated, failures}`, where `status` \
                       is `ok` only when every issue was archived. By `jql`, returns \
                       `{status: submitted, task_id}`: nothing is archived yet, so check with \
                       `jira_archive_status`. Requires the Jira administrator permission and a \
                       Premium or Enterprise plan. Jira Cloud only; not tested against a site. \
                       Mirrors `jiraiya jira archive` (and `--dry-run`).",
        annotations(
            title = "Archive Jira issues",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_archive(
        &self,
        Parameters(params): Parameters<ArchiveParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            // Refused before credentials are asked for.
            check_archive_params(&params)?;
            let (client, _) = create_client()?;
            archive_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: unarchive issues.
    #[tool(
        description = "Bring archived JIRA issues back into search and boards, by `keys` (at \
                       most 1,000); their sub-tasks come with them. Requires `confirm: true`; \
                       `dry_run: true` returns the request instead. Returns YAML `{status, \
                       problem, requested, updated, failures}`, where `status` is `ok` only \
                       when every issue was unarchived. Requires the Jira administrator \
                       permission and a Premium or Enterprise plan. Jira Cloud only; not \
                       tested against a site. Mirrors `jiraiya jira unarchive` (and \
                       `--dry-run`).",
        annotations(
            title = "Unarchive Jira issues",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_unarchive(
        &self,
        Parameters(params): Parameters<UnarchiveParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            require_confirm("unarchive issues", params.confirm, params.dry_run)?;
            let (client, _) = create_client()?;
            unarchive_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: show an archiving task.
    #[tool(
        description = "Show how a task started by `jira_archive` (by `jql`) or \
                       `jira_export_archived` went: YAML `{task_id, status, progress_percent, \
                       message, report, result}`, with `problem` when it failed or did not \
                       archive every issue. Jira Cloud only; not tested against a site. \
                       Mirrors `jiraiya jira archive-status`.",
        annotations(
            title = "Show Jira archiving task",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_archive_status(
        &self,
        Parameters(params): Parameters<ArchiveStatusParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            archive_status_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(true, yaml))
    }

    /// Tool: export archived issues.
    #[tool(
        description = "Ask JIRA to export archived issues as a CSV file. No file is returned \
                       or written: Jira emails a link to the account jiraiya signs in as, when \
                       the file is ready. All filters are optional (`projects`, \
                       `archived_by`, `reporters`, `issue_types`, and `archived_after` with \
                       `archived_before`); without any, every archived issue on the site is \
                       exported, and an empty list or blank value is refused. Requires \
                       `confirm: true`; `dry_run: true` returns the request instead. Returns \
                       YAML `{status: submitted, file_written: false, delivery, task_id, ...}`. \
                       Requires the Jira administrator permission and a Premium or Enterprise \
                       plan. Jira Cloud only; not tested against a site. Mirrors `jiraiya jira \
                       export-archived` (and `--dry-run`).",
        annotations(
            title = "Export archived Jira issues",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_export_archived(
        &self,
        Parameters(params): Parameters<ExportArchivedParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            require_confirm("export archived issues", params.confirm, params.dry_run)?;
            let (client, _) = create_client()?;
            export_archived_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::{json, Value};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::test_support::atlassian_env::AtlassianEnvGuard;
    use crate::test_support::writes_sent;

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
    }

    async fn mount(server: &MockServer, verb: &str, at: &str, status: u16, body: Value) {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(server)
            .await;
    }

    fn keys(keys: &[&str]) -> Option<Vec<String>> {
        Some(keys.iter().map(|k| (*k).to_string()).collect())
    }

    /// A server with one query match, archiving, a task and an export.
    async fn server() -> MockServer {
        let server = MockServer::start().await;
        mount(
            &server,
            "POST",
            "/rest/api/3/jql/parse",
            200,
            json!({"queries": [{"errors": []}]}),
        )
        .await;
        mount(
            &server,
            "POST",
            "/rest/api/3/search/approximate-count",
            200,
            json!({"count": 2}),
        )
        .await;
        mount(
            &server,
            "POST",
            "/rest/api/3/search/jql",
            200,
            json!({"issues": [{"id": "1", "key": "A-1", "fields": {"summary": "One"}}]}),
        )
        .await;
        mount(
            &server,
            "POST",
            "/rest/api/3/issue/archive",
            202,
            json!("https://example.atlassian.net/rest/api/3/task/1010"),
        )
        .await;
        mount(
            &server,
            "PUT",
            "/rest/api/3/issue/archive",
            200,
            json!({"numberOfIssuesUpdated": 1, "errors": {
                "issuesNotFound": {"count": 1, "issueIdsOrKeys": ["A-2"]}
            }}),
        )
        .await;
        mount(
            &server,
            "PUT",
            "/rest/api/3/issue/unarchive",
            200,
            json!({"numberOfIssuesUpdated": 1}),
        )
        .await;
        mount(
            &server,
            "PUT",
            "/rest/api/3/issues/archive/export",
            202,
            json!({"taskId": "10990", "status": "ENQUEUED"}),
        )
        .await;
        mount(
            &server,
            "GET",
            "/rest/api/3/task/1010",
            200,
            json!({"id": "1010", "status": "COMPLETE", "progress": 100}),
        )
        .await;
        server
    }

    /// The archiving requests `server` got.
    async fn sent(server: &MockServer) -> Vec<String> {
        writes_sent(server)
            .await
            .into_iter()
            .filter(|sent| sent.contains("/issue/") || sent.contains("/issues/"))
            .collect()
    }

    fn jql(expected: Option<u64>, confirm: bool, dry_run: bool) -> ArchiveParams {
        ArchiveParams {
            jql: Some("project = A".to_string()),
            expected_issue_count: expected,
            confirm,
            dry_run,
            ..ArchiveParams::default()
        }
    }

    #[tokio::test]
    async fn writes_need_confirmation_and_dry_runs_send_nothing() {
        let server = server().await;
        let client = client(&server);
        let by_keys = |confirm, dry_run| ArchiveParams {
            keys: keys(&["A-1"]),
            confirm,
            dry_run,
            ..ArchiveParams::default()
        };
        for err in [
            archive_yaml(&client, &by_keys(false, false)).await,
            archive_yaml(&client, &jql(Some(2), false, false)).await,
            unarchive_yaml(
                &client,
                &UnarchiveParams {
                    keys: vec!["A-1".to_string()],
                    ..UnarchiveParams::default()
                },
            )
            .await,
            export_archived_yaml(&client, &ExportArchivedParams::default()).await,
        ] {
            let err = err.unwrap_err().to_string();
            assert!(err.contains("confirm: true"), "{err}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());

        let out = archive_yaml(&client, &by_keys(false, true)).await.unwrap();
        assert!(out.contains("Would archive 1 issue (A-1)"), "{out}");
        let out = archive_yaml(&client, &jql(None, false, true))
            .await
            .unwrap();
        assert!(out.contains("issue_count: 2\n"), "{out}");
        assert!(out.contains("A-1 One"), "{out}");
        let out = export_archived_yaml(
            &client,
            &ExportArchivedParams {
                dry_run: true,
                ..ExportArchivedParams::default()
            },
        )
        .await
        .unwrap();
        assert!(out.contains("every archived issue on the site"), "{out}");
        assert!(sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn empty_and_blank_arguments_send_nothing() {
        let server = server().await;
        let client = client(&server);
        let params = |keys: Option<Vec<String>>, jql: Option<&str>| ArchiveParams {
            keys,
            jql: jql.map(str::to_string),
            confirm: true,
            ..ArchiveParams::default()
        };
        for bad in [
            params(None, None),
            params(keys(&[]), None),
            params(keys(&[""]), None),
            params(keys(&["A-1", " "]), None),
            params(None, Some("")),
            params(keys(&["A-1"]), Some(" ")),
            params(keys(&["A-1"]), Some("project = A")),
            params(None, Some("project = A")),
            ArchiveParams {
                expected_issue_count: Some(1),
                ..params(keys(&["A-1"]), None)
            },
        ] {
            archive_yaml(&client, &bad).await.unwrap_err();
        }
        export_archived_yaml(
            &client,
            &ExportArchivedParams {
                projects: Some(Vec::new()),
                confirm: true,
                ..ExportArchivedParams::default()
            },
        )
        .await
        .unwrap_err();
        unarchive_yaml(
            &client,
            &UnarchiveParams {
                confirm: true,
                ..UnarchiveParams::default()
            },
        )
        .await
        .unwrap_err();
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn answers_say_what_was_and_was_not_done() {
        let server = server().await;
        let client = client(&server);
        let out = archive_yaml(
            &client,
            &ArchiveParams {
                keys: keys(&["A-1", "A-2"]),
                confirm: true,
                ..ArchiveParams::default()
            },
        )
        .await
        .unwrap();
        assert!(out.starts_with("status: partial\nproblem: "), "{out}");
        assert!(out.contains("issuesNotFound"), "{out}");

        let out = unarchive_yaml(
            &client,
            &UnarchiveParams {
                keys: vec!["A-1".to_string()],
                confirm: true,
                dry_run: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(out, "status: ok\nrequested: 1\nupdated: 1\n");

        let err = archive_yaml(&client, &jql(Some(1), true, false))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("now matches about 2"), "{err}");
        let out = archive_yaml(&client, &jql(Some(2), true, false))
            .await
            .unwrap();
        assert!(
            out.starts_with("status: submitted\ntask_id: '1010'\n"),
            "{out}"
        );

        let out = archive_status_yaml(
            &client,
            &ArchiveStatusParams {
                task_id: "1010".to_string(),
            },
        )
        .await
        .unwrap();
        assert!(out.contains("no count of issues"), "{out}");
        assert!(out.contains("status: COMPLETE"), "{out}");

        let out = export_archived_yaml(
            &client,
            &ExportArchivedParams {
                confirm: true,
                ..ExportArchivedParams::default()
            },
        )
        .await
        .unwrap();
        assert!(out.contains("file_written: false\n"), "{out}");
        assert!(out.contains("emails a link"), "{out}");
        assert!(out.contains("task_id: '10990'"), "{out}");
    }

    #[test]
    fn the_status_word_follows_the_count() {
        for (updated, status) in [(None, "unknown"), (Some(0), "failed"), (Some(2), "ok")] {
            let report = IssueArchiveReport {
                updated,
                failures: Vec::new(),
            };
            let out = by_key_yaml(ArchiveAction::Archive, 2, &report).unwrap();
            assert!(out.starts_with(&format!("status: {status}\n")), "{out}");
        }
    }

    #[tokio::test]
    async fn handlers_refuse_before_credentials_and_reach_the_api() {
        let server = server().await;
        let handler = JiraiyaServer::new();
        // No credentials are needed to be refused.
        handler
            .jira_archive(Parameters(ArchiveParams::default()))
            .await
            .unwrap_err();
        handler
            .jira_unarchive(Parameters(UnarchiveParams::default()))
            .await
            .unwrap_err();
        handler
            .jira_export_archived(Parameters(ExportArchivedParams::default()))
            .await
            .unwrap_err();

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        handler
            .jira_archive(Parameters(jql(None, false, true)))
            .await
            .unwrap();
        handler
            .jira_unarchive(Parameters(UnarchiveParams {
                keys: vec!["A-1".to_string()],
                confirm: true,
                dry_run: false,
            }))
            .await
            .unwrap();
        handler
            .jira_export_archived(Parameters(ExportArchivedParams {
                confirm: true,
                ..ExportArchivedParams::default()
            }))
            .await
            .unwrap();
        handler
            .jira_archive_status(Parameters(ArchiveStatusParams {
                task_id: "1010".to_string(),
            }))
            .await
            .unwrap();
    }
}
