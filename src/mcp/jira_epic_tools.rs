//! MCP tool handler for JIRA Cloud epic progress, hierarchy and cross-project
//! dependencies (`jira_epic_progress`).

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
use crate::atlassian::jira_epic::{EpicProgressOptions, EpicTarget};
use crate::cli::atlassian::helpers::create_client;

/// Default `limit` of `jira_epic_progress`, matching `jira epic progress`.
const fn default_limit_50() -> u32 {
    50
}

/// Parameters for the `jira_epic_progress` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraEpicProgressParams {
    /// Specific epic (or parent) issue keys to inspect. Choose one of `keys`,
    /// `project`, or `board_id`.
    #[serde(default)]
    pub keys: Option<Vec<String>>,
    /// Project key or ID whose epics to inspect. Choose one of `keys`,
    /// `project`, or `board_id`.
    #[serde(default)]
    pub project: Option<String>,
    /// Agile board ID whose epics to inspect. Choose one of `keys`, `project`,
    /// or `board_id`.
    #[serde(default)]
    pub board_id: Option<u64>,
    /// With `board_id`, keep only epics that are done (`true`) or not done
    /// (`false`); omit for all.
    #[serde(default)]
    pub done: Option<bool>,
    /// Also fetch sub-tasks of each epic's direct children (default: `false`).
    #[serde(default)]
    pub include_subtasks: bool,
    /// Story-points field ID (e.g. `customfield_10016`) or display name (e.g.
    /// `"Story Points"`). Omit to auto-detect Jira's story-points custom fields.
    #[serde(default)]
    pub points_field: Option<String>,
    /// Maximum number of epics for `project` or `board_id`; `0` means unlimited
    /// (default: 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
}

/// Resolves and validates the [`EpicTarget`] requested by `params`.
fn epic_target(params: &JiraEpicProgressParams) -> Result<EpicTarget> {
    if params.done.is_some() && params.board_id.is_none() {
        bail!("`done` can only be used together with `board_id`.");
    }
    match (
        params.keys.as_ref(),
        params.project.as_deref(),
        params.board_id,
    ) {
        (Some(keys), None, None) => {
            if keys.is_empty() {
                bail!("`keys` must contain at least one epic key.");
            }
            Ok(EpicTarget::Keys(keys.clone()))
        }
        (None, Some(project), None) => Ok(EpicTarget::Project {
            key: project.to_string(),
            limit: params.limit,
        }),
        (None, None, Some(board_id)) => Ok(EpicTarget::Board {
            board_id,
            done: params.done,
            limit: params.limit,
        }),
        (None, None, None) => bail!("Provide one of `keys`, `project`, or `board_id`."),
        _ => bail!("Provide only one of `keys`, `project`, or `board_id`."),
    }
}

/// Runs `jira_epic_progress` against an injected client and serializes the report as YAML.
pub(crate) async fn epic_progress_yaml(
    client: &AtlassianClient,
    params: &JiraEpicProgressParams,
) -> Result<String> {
    let target = epic_target(params)?;
    let options = EpicProgressOptions {
        include_subtasks: params.include_subtasks,
        points_field: params.points_field.clone(),
    };
    let report = client.get_epic_hierarchy(&target, &options).await?;
    serde_norway::to_string(&report).context("Failed to serialize epic hierarchy report as YAML")
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_epic_tool_router` fn.
#[tool_router(router = jira_epic_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: inspect epic progress, children hierarchy and cross-project dependencies.
    #[tool(
        description = "Inspect JIRA Cloud epic progress, issue hierarchy and cross-project \
                       dependencies. Select epics with exactly one of `keys` (specific epic or \
                       parent keys), `project` (all epics in a project), or `board_id` (epics \
                       on an agile board, optionally filtered by `done: true|false`). Returns \
                       each epic's children with issue counts and story points by Jira status \
                       category (`todo`, `in_progress`, `done`), percentage done, optional \
                       `subtasks` (when `include_subtasks: true`), and cross-project issue \
                       links. Auto-detects story-points fields unless `points_field` is given. \
                       Jira Cloud only. Returns YAML. Mirrors `jiraiya jira epic progress`.",
        annotations(
            title = "Get Jira epic progress and hierarchy",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_epic_progress(
        &self,
        Parameters(params): Parameters<JiraEpicProgressParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            epic_progress_yaml(&client, &params).await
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
    use crate::atlassian::auth::test_util::EnvGuard;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn parse_params(value: serde_json::Value) -> JiraEpicProgressParams {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn epic_target_validates_selectors_and_done_flag() {
        assert_eq!(
            epic_target(&parse_params(json!({"keys": ["PROJ-1"]}))).unwrap(),
            EpicTarget::Keys(vec!["PROJ-1".into()])
        );
        assert_eq!(
            epic_target(&parse_params(json!({"project": "PROJ", "limit": 20}))).unwrap(),
            EpicTarget::Project {
                key: "PROJ".into(),
                limit: 20
            }
        );
        assert_eq!(
            epic_target(&parse_params(json!({"board_id": 9, "done": false}))).unwrap(),
            EpicTarget::Board {
                board_id: 9,
                done: Some(false),
                limit: 50
            }
        );

        assert!(epic_target(&parse_params(json!({}))).is_err());
        assert!(epic_target(&parse_params(json!({"keys": []}))).is_err());
        assert!(epic_target(&parse_params(json!({"keys": ["P-1"], "project": "P"}))).is_err());
        assert!(epic_target(&parse_params(json!({"project": "P", "board_id": 1}))).is_err());
        assert!(epic_target(&parse_params(json!({"project": "P", "done": true}))).is_err());
    }

    #[tokio::test]
    async fn jira_epic_progress_tool_returns_yaml_hierarchy_report() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "id": "customfield_10016",
                    "name": "Story Points",
                    "custom": true,
                    "schema": {"type": "number"}
                }
            ])))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [
                    {
                        "id": "10",
                        "key": "PROJ-1",
                        "fields": {
                            "summary": "Epic Alpha",
                            "project": {"key": "PROJ"},
                            "issuetype": {"name": "Epic", "subtask": false},
                            "status": {"name": "In Progress", "statusCategory": {"key": "indeterminate"}},
                            "issuelinks": []
                        }
                    }
                ]
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [
                    {
                        "id": "11",
                        "key": "PROJ-2",
                        "fields": {
                            "summary": "First story",
                            "project": {"key": "PROJ"},
                            "issuetype": {"name": "Story", "subtask": false},
                            "status": {"name": "Done", "statusCategory": {"key": "done"}},
                            "parent": {"id": "10", "key": "PROJ-1"},
                            "customfield_10016": 5.0,
                            "issuelinks": [
                                {
                                    "id": "L-9",
                                    "type": {"name": "Blocks", "inward": "is blocked by", "outward": "blocks"},
                                    "outwardIssue": {
                                        "key": "OTHER-3",
                                        "fields": {"summary": "Downstream task"}
                                    }
                                }
                            ]
                        }
                    }
                ]
            })))
            .mount(&server)
            .await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());

        let result = JiraiyaServer::new()
            .jira_epic_progress(Parameters(parse_params(json!({
                "keys": ["PROJ-1"]
            }))))
            .await
            .unwrap();
        let yaml = &result.content[0].as_text().unwrap().text;
        assert!(yaml.contains("source: keys"), "{yaml}");
        assert!(yaml.contains("key: PROJ-1"), "{yaml}");
        assert!(yaml.contains("percent_done: 100.0"), "{yaml}");
        assert!(yaml.contains("target_key: OTHER-3"), "{yaml}");

        // Invalid selector returns an MCP tool error.
        let err = JiraiyaServer::new()
            .jira_epic_progress(Parameters(parse_params(json!({}))))
            .await
            .unwrap_err();
        assert!(err.message.contains("Provide one of"), "{err:?}");
    }
}
