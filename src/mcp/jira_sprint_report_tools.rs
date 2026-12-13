//! MCP tool handler for a sprint's outcome report.

use anyhow::{Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::Deserialize;

use super::error::tool_error;
use super::jira_tools::chosen_sprint;
use super::server::JiraiyaServer;
use super::truncate::build_truncated_result;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_sprint::SprintPosition;
use crate::atlassian::jira_sprint_report::{SprintReportOptions, DEFAULT_SCAN_LIMIT};
use crate::cli::atlassian::helpers::create_client;

/// Parameters for the `jira_sprint_report` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct SprintReportParams {
    /// Sprint ID. Give this, or `board_id` and `position`.
    #[serde(default)]
    pub sprint_id: Option<u64>,
    /// Board whose current or previous sprint to report on (with `position`,
    /// in place of `sprint_id`).
    #[serde(default)]
    pub board_id: Option<u64>,
    /// Which of the board's sprints: `current` (the active one) or `previous`
    /// (the one closed last). The `next` one has not started and is refused.
    #[serde(default)]
    pub position: Option<SprintPosition>,
    /// Projects to search for removed issues besides the board's: one removed
    /// from the sprint and then moved elsewhere.
    #[serde(default)]
    pub projects: Vec<String>,
    /// Estimation field ID or display name, in place of the board's.
    #[serde(default)]
    pub points_field: Option<String>,
    /// Most recently updated issues to search for removed ones, `0` for all
    /// (default 10000). Reaching it makes the report incomplete.
    #[serde(default)]
    pub scan_limit: Option<u32>,
}

/// Runs `jira_sprint_report` against `client` and serializes the report as
/// YAML.
pub(crate) async fn sprint_report_yaml(
    client: &AtlassianClient,
    params: SprintReportParams,
) -> Result<String> {
    let sprint_id =
        chosen_sprint(client, params.sprint_id, params.board_id, params.position).await?;
    let options = SprintReportOptions {
        projects: params.projects,
        points_field: params.points_field,
        scan_limit: params.scan_limit.unwrap_or(DEFAULT_SCAN_LIMIT),
    };
    let report = client.sprint_report(sprint_id, &options).await?;
    serde_norway::to_string(&report).context("Failed to serialize sprint report as YAML")
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_sprint_report_tool_router` fn.
#[tool_router(router = jira_sprint_report_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: report a sprint's outcome from its issues' histories.
    #[tool(
        description = "Report what an active or closed JIRA Cloud sprint committed to, completed \
                       and carried over. Name it with `sprint_id`, or with `board_id` and \
                       `position` (`current` or `previous`). Rebuilt from issue histories and \
                       changes nothing. Returns YAML: `complete` (false, with \
                       `incomplete_reasons`, when something is known to be missing: do not \
                       present such a report as complete), `warnings`, `sprint`, `start`, `end`, \
                       `estimate` (the board's field), `done_statuses`, `scanned`, `limitations` \
                       (what the report cannot know: deleted or unseen issues, ones moved out of \
                       the scanned `projects`, search lag), `subtasks_not_counted`, `summary` \
                       (`committed`, `committed_completed`, `done_before_start`, `added`, \
                       `removed`, `completed`, `completed_outside_sprint`, `not_completed` which \
                       a closed sprint carried over, `carried_in`, `final_scope`, \
                       `estimate_change` and `by_status_category`, each with `issues`, `points`, \
                       `unestimated` and `keys`) and per-issue `issues`. A reply too long is cut \
                       at its end. Committed means in the sprint at its start date and not \
                       already done then; done means in the board's last column. Jira Cloud \
                       only. Mirrors `jiraiya jira sprint report`.",
        annotations(
            title = "Report a Jira sprint's outcome",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_sprint_report(
        &self,
        Parameters(params): Parameters<SprintReportParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            sprint_report_yaml(&client, params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_support::sprint_report::{serve, site};

    #[tokio::test(flavor = "current_thread")]
    async fn the_tool_reports_the_previous_sprint_of_a_board() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let server = site().await;
        serve(
            &server,
            "GET",
            "/rest/agile/1.0/board/3/sprint",
            serde_json::json!({"values": [crate::test_support::sprint_report::sprint("closed")],
                               "isLast": true}),
        )
        .await;
        let _home = guard.set_credentials(&server.uri());

        let result = JiraiyaServer::new()
            .jira_sprint_report(Parameters(SprintReportParams {
                board_id: Some(3),
                position: Some(SprintPosition::Previous),
                ..Default::default()
            }))
            .await
            .unwrap();
        let text = result.content[0].as_text().unwrap().text.as_str();
        let report: serde_norway::Value = serde_norway::from_str(text).unwrap();
        assert_eq!(report["complete"], true);
        assert_eq!(report["sprint"]["id"], 42);
        assert_eq!(report["summary"]["committed"]["issues"], 3);
        // A reply over the size cap is cut at its end, so what says how far to
        // trust it comes before the lists.
        let at = |key: &str| text.find(&format!("\n{key}:")).unwrap();
        for first in ["scanned", "limitations"] {
            assert!(at(first) < at("summary"), "{text}");
            assert!(at(first) < at("issues"), "{text}");
        }
    }

    #[tokio::test]
    async fn a_call_that_names_no_sprint_is_refused() {
        let client = AtlassianClient::new("http://127.0.0.1:1", "u@e.com", "tok").unwrap();
        let error = sprint_report_yaml(&client, SprintReportParams::default())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Give `sprint_id`"), "{error}");
    }
}
