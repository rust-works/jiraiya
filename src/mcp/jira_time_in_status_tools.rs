//! MCP tool handler for computing Jira time in status, cycle time, and lead
//! time from issue changelogs.

use anyhow::{bail, Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::Deserialize;

use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::build_truncated_result;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_time_in_status::{TimeInStatusOptions, TimeInStatusSelection};
use crate::cli::atlassian::helpers::create_client;

/// Default `limit` when selecting issues by JQL, matching `jira time-in-status`.
const DEFAULT_JQL_LIMIT: u32 = 50;

/// Parameters for the `jira_time_in_status` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct TimeInStatusParams {
    /// JIRA issue keys or IDs to analyze (mutually exclusive with `jql`).
    #[serde(default)]
    pub keys: Option<Vec<String>>,
    /// JQL query selecting issues to analyze (mutually exclusive with `keys`).
    #[serde(default)]
    pub jql: Option<String>,
    /// Maximum number of issues to fetch when using `jql`; `0` means unlimited
    /// (default 50). Cannot be combined with `keys`.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Status names (case-insensitive) or IDs that start cycle time. Defaults
    /// to Jira's `indeterminate` (In Progress) status category.
    #[serde(default)]
    pub start_statuses: Option<Vec<String>>,
    /// Status names (case-insensitive) or IDs that complete lead and cycle
    /// time. Defaults to Jira's `done` (Done) status category.
    #[serde(default)]
    pub done_statuses: Option<Vec<String>>,
}

/// Validates and converts [`TimeInStatusParams`] into a selection and options.
fn build_request(
    params: &TimeInStatusParams,
) -> Result<(TimeInStatusSelection, TimeInStatusOptions)> {
    let selection = match (&params.keys, &params.jql) {
        (Some(_), Some(_)) => {
            bail!("Pass either `keys` or `jql`, not both.");
        }
        (None, None) => {
            bail!("Provide either `keys` or `jql` to select issues.");
        }
        (Some(keys), None) => {
            if params.limit.is_some() {
                bail!("`limit` applies only to `jql` queries and cannot be combined with `keys`.");
            }
            if keys.iter().all(|k| k.trim().is_empty()) {
                bail!("Provide at least one non-empty issue key in `keys`.");
            }
            TimeInStatusSelection::Keys(keys.clone())
        }
        (None, Some(jql)) => {
            let trimmed = jql.trim();
            if trimmed.is_empty() {
                bail!("`jql` must not be empty.");
            }
            TimeInStatusSelection::Jql {
                query: trimmed.to_string(),
                limit: params.limit.unwrap_or(DEFAULT_JQL_LIMIT),
            }
        }
    };

    let options = TimeInStatusOptions {
        start_statuses: params.start_statuses.clone().unwrap_or_default(),
        done_statuses: params.done_statuses.clone().unwrap_or_default(),
    };

    Ok((selection, options))
}

/// Runs `jira_time_in_status` against `client` and serializes the report as YAML.
pub(crate) async fn time_in_status_yaml(
    client: &AtlassianClient,
    params: &TimeInStatusParams,
) -> Result<String> {
    let (selection, options) = build_request(params)?;
    let report = client.get_time_in_status(&selection, &options).await?;
    serde_norway::to_string(&report).context("Failed to serialize time-in-status report as YAML")
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_time_in_status_tool_router` fn.
#[tool_router(router = jira_time_in_status_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: compute time in status, cycle time, and lead time from Jira changelogs.
    #[tool(
        description = "Compute time in status, cycle time and lead time from JIRA Cloud issue \
                       changelogs. Pass `keys` (one or more issue keys, IDs, or URLs) or `jql` \
                       (with optional `limit`, default 50, `0` for unlimited), not both. Uses \
                       Jira Cloud's bulk issue and status-filtered changelog endpoints rather \
                       than one call per issue. Returns YAML with `as_of`, per-issue `issues` \
                       (created, started_at, completed_at, resolution_date, age, lead_time, \
                       cycle_time, and per-status `statuses` with `duration`, `seconds`, \
                       `visits`, `current`, `first_entered`, `last_exited`), a cohort `summary` \
                       (`min`, `median`, `p85`, `mean`, `max` for lead and cycle time, plus \
                       `by_status` aggregates), `total`, `has_more`, and `errors` for keys that \
                       could not be read without failing the rest. By default cycle time starts \
                       on first entry into an `indeterminate` (In Progress) status and \
                       lead/cycle time complete on entering the final contiguous `done` stretch \
                       (reopened issues are not completed); pass `start_statuses` or \
                       `done_statuses` (names or IDs) to override. Jira Cloud only. Mirrors \
                       `jiraiya jira time-in-status`.",
        annotations(
            title = "Compute Jira time in status, cycle time and lead time",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_time_in_status(
        &self,
        Parameters(params): Parameters<TimeInStatusParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            time_in_status_yaml(&client, &params).await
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

    #[test]
    fn validates_parameter_combinations() {
        let err = build_request(&TimeInStatusParams::default()).unwrap_err();
        assert!(err.to_string().contains("either `keys` or `jql`"));

        let err = build_request(&TimeInStatusParams {
            keys: Some(vec!["PROJ-1".into()]),
            jql: Some("project = PROJ".into()),
            ..Default::default()
        })
        .unwrap_err();
        assert!(err.to_string().contains("not both"));

        let err = build_request(&TimeInStatusParams {
            keys: Some(vec!["PROJ-1".into()]),
            limit: Some(10),
            ..Default::default()
        })
        .unwrap_err();
        assert!(err.to_string().contains("cannot be combined with `keys`"));

        let err = build_request(&TimeInStatusParams {
            keys: Some(vec!["  ".into()]),
            ..Default::default()
        })
        .unwrap_err();
        assert!(err.to_string().contains("non-empty issue key"));

        let err = build_request(&TimeInStatusParams {
            jql: Some("   ".into()),
            ..Default::default()
        })
        .unwrap_err();
        assert!(err.to_string().contains("must not be empty"));
    }

    #[tokio::test]
    async fn time_in_status_yaml_serializes_report() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [{
                    "id": "10001",
                    "key": "PROJ-1",
                    "fields": {
                        "summary": "Fast fix",
                        "created": "2026-04-01T00:00:00.000+0000",
                        "status": {"id": "10001", "name": "Done", "statusCategory": {"key": "done"}}
                    }
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/changelog/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issueChangeLogs": [{
                    "issueId": "10001",
                    "changeHistories": [
                        {
                            "id": "1",
                            "created": "2026-04-01T01:00:00.000+0000",
                            "items": [{"field": "status", "from": "1", "fromString": "To Do", "to": "3", "toString": "In Progress"}]
                        },
                        {
                            "id": "2",
                            "created": "2026-04-01T04:00:00.000+0000",
                            "items": [{"field": "status", "from": "3", "fromString": "In Progress", "to": "10001", "toString": "Done"}]
                        }
                    ]
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/status"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"id": "1", "name": "To Do", "statusCategory": {"key": "new"}},
                {"id": "3", "name": "In Progress", "statusCategory": {"key": "indeterminate"}},
                {"id": "10001", "name": "Done", "statusCategory": {"key": "done"}}
            ])))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@e.com", "tok").unwrap();
        let yaml = time_in_status_yaml(
            &client,
            &TimeInStatusParams {
                keys: Some(vec!["PROJ-1".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let parsed: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(parsed["issues"][0]["key"], "PROJ-1");
        assert_eq!(parsed["issues"][0]["lead_time"], "4h");
        assert_eq!(parsed["issues"][0]["cycle_time"], "3h");
        assert_eq!(parsed["summary"]["completed_count"], 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jira_time_in_status_handler_reads_through_client() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/jql/parse"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "queries": [{"query": "project = PROJ", "errors": []}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": []
            })))
            .mount(&server)
            .await;

        let _home = guard.set_credentials(&server.uri());

        let mcp = JiraiyaServer::new();
        let result = mcp
            .jira_time_in_status(Parameters(TimeInStatusParams {
                jql: Some("project = PROJ".into()),
                limit: Some(10),
                ..Default::default()
            }))
            .await
            .unwrap();
        let text = result.content[0].as_text().unwrap().text.as_str();
        assert!(text.contains("issues: []"), "{text}");
        assert!(text.contains("total: 0"), "{text}");
    }
}
