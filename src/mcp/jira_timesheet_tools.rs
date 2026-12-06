//! MCP tool handler for cross-issue JIRA Cloud worklog timesheets.

use anyhow::{anyhow, Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::Deserialize;

use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::build_truncated_result;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_timesheet::{
    parse_timesheet_date, TimesheetQuery, DEFAULT_TIMESHEET_MAX_ISSUES,
};
use crate::cli::atlassian::helpers::create_client;

/// Default `max_issues` of `jira_worklog_timesheet`, matching
/// `jira worklog timesheet`.
const fn default_max_issues() -> u32 {
    DEFAULT_TIMESHEET_MAX_ISSUES
}

/// Parameters for the `jira_worklog_timesheet` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TimesheetParams {
    /// Start date, inclusive (`YYYY-MM-DD`, e.g., `2026-04-01`).
    pub from: String,
    /// End date, inclusive (`YYYY-MM-DD`, e.g., `2026-04-07`). When omitted,
    /// defaults to today in your Jira profile's time zone (or UTC if none is
    /// set).
    #[serde(default)]
    pub to: Option<String>,
    /// User to include: `me` (default when omitted) for the authenticated
    /// caller, `all` for every user, an Atlassian account ID, or a display name
    /// or email.
    #[serde(default)]
    pub user: Option<String>,
    /// Optional project key narrowing candidate issues (e.g., `PROJ`).
    #[serde(default)]
    pub project: Option<String>,
    /// Optional additional JQL filter (conditions only, without `ORDER BY`).
    #[serde(default)]
    pub jql: Option<String>,
    /// Maximum number of candidate issues to scan. `0` means unlimited
    /// (default 500).
    #[serde(default = "default_max_issues")]
    pub max_issues: u32,
}

/// Parses `TimesheetParams` into a [`TimesheetQuery`].
fn parse_timesheet_params(params: &TimesheetParams) -> Result<TimesheetQuery> {
    let from =
        parse_timesheet_date(&params.from).map_err(|msg| anyhow!("invalid `from` date: {msg}"))?;
    let to = params
        .to
        .as_deref()
        .map(|raw| parse_timesheet_date(raw).map_err(|msg| anyhow!("invalid `to` date: {msg}")))
        .transpose()?;
    Ok(TimesheetQuery {
        from,
        to,
        user: params.user.clone(),
        project: params.project.clone(),
        jql: params.jql.clone(),
        max_issues: params.max_issues,
    })
}

pub(crate) async fn worklog_timesheet_yaml(
    client: &AtlassianClient,
    query: &TimesheetQuery,
) -> Result<String> {
    let sheet = client.get_timesheet(query).await?;
    serde_norway::to_string(&sheet).context("Failed to serialize timesheet as YAML")
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_timesheet_tool_router` fn.
#[tool_router(router = jira_timesheet_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: build a cross-issue JIRA Cloud worklog timesheet.
    #[tool(
        description = "Build a JIRA Cloud timesheet of worklogs across issues for a user (or all \
                       users) over a calendar date range (`from`..=`to`, `YYYY-MM-DD`, evaluated \
                       in your Jira profile's time zone or UTC when none is set; `to` defaults \
                       to today). `user` defaults to `me`, and also accepts `all`, an account \
                       ID, or an exact display name or email. Optional `project` and `jql` \
                       (conditions only, without ORDER BY) narrow candidate issues; `max_issues` \
                       caps scanned issues (default 500, 0 for unlimited) and sets `has_more` \
                       when reached. Returns YAML with individual `entries` and totals overall, \
                       `by_issue`, `by_date`, and `by_author`. Mirrors \
                       `jiraiya jira worklog timesheet`.",
        annotations(
            title = "Jira worklog timesheet",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_worklog_timesheet(
        &self,
        Parameters(params): Parameters<TimesheetParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let query = parse_timesheet_params(&params)?;
            let (client, _) = create_client()?;
            worklog_timesheet_yaml(&client, &query).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::auth::test_util::EnvGuard;

    const ALICE_ID: &str = "123456:00000000-0000-0000-0000-00000000000a";

    fn params(value: serde_json::Value) -> TimesheetParams {
        serde_json::from_value(value).unwrap()
    }

    fn mock_client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap()
    }

    async fn mount_timesheet_mocks(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/myself"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "accountId": ALICE_ID,
                "displayName": "Alice",
                "timeZone": "UTC"
            })))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/jql/parse"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "queries": [{"query": "ok"}]
            })))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [{
                    "key": "PROJ-1",
                    "fields": {
                        "summary": "Build timesheet",
                        "worklog": {
                            "total": 1,
                            "worklogs": [{
                                "id": "10",
                                "author": {
                                    "displayName": "Alice",
                                    "accountId": ALICE_ID
                                },
                                "timeSpent": "2h",
                                "timeSpentSeconds": 7200,
                                "started": "2026-04-02T09:00:00.000+0000"
                            }]
                        }
                    }
                }]
            })))
            .mount(server)
            .await;
    }

    #[test]
    fn parse_timesheet_params_rejects_bad_dates() {
        let bad_from = parse_timesheet_params(&params(json!({"from": "2026-02-30"})))
            .unwrap_err()
            .to_string();
        assert!(bad_from.contains("invalid `from` date"), "{bad_from}");

        let bad_to = parse_timesheet_params(&params(json!({"from": "2026-04-01", "to": "nope"})))
            .unwrap_err()
            .to_string();
        assert!(bad_to.contains("invalid `to` date"), "{bad_to}");
    }

    #[tokio::test]
    async fn worklog_timesheet_yaml_returns_yaml_and_propagates_errors() {
        let server = MockServer::start().await;
        mount_timesheet_mocks(&server).await;

        let client = mock_client(&server);
        let q = parse_timesheet_params(&params(json!({"from": "2026-04-01", "to": "2026-04-07"})))
            .unwrap();
        let yaml = worklog_timesheet_yaml(&client, &q).await.unwrap();
        assert!(yaml.contains("total_time_spent: 2h"), "{yaml}");
        assert!(yaml.contains("issue_key: PROJ-1"), "{yaml}");

        let bad_q =
            parse_timesheet_params(&params(json!({"from": "2026-04-10", "to": "2026-04-01"})))
                .unwrap();
        let err = worklog_timesheet_yaml(&client, &bad_q).await.unwrap_err();
        assert!(err.to_string().contains("is after end date"), "{err}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_worklog_timesheet_handler_executes_against_mock_server() {
        let server = MockServer::start().await;
        mount_timesheet_mocks(&server).await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let s = JiraiyaServer::new();

        let result = s
            .jira_worklog_timesheet(Parameters(params(json!({
                "from": "2026-04-01",
                "to": "2026-04-07"
            }))))
            .await
            .unwrap();
        let text = &result.content[0].as_text().unwrap().text;
        assert!(text.contains("total_time_spent: 2h"), "{text}");
        assert!(text.contains("Build timesheet"), "{text}");

        // Invalid date fails before touching credentials/network
        let err = s
            .jira_worklog_timesheet(Parameters(params(json!({"from": "bad"}))))
            .await
            .unwrap_err();
        assert!(err.message.contains("invalid `from` date"), "{err:?}");
    }
}
