//! MCP tool handler for cloning a JIRA issue (`jira_clone`).
//!
//! A thin handler over [`crate::atlassian::jira_clone`], which the CLI's
//! `jira clone` shares; `jira_clone_yaml` takes the client directly so tests
//! can point it at a `wiremock` server.

use std::collections::BTreeMap;

use anyhow::Result;
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::Deserialize;

use super::cancel::{tool_error_or_cancelled, TaskCall};
use super::server::JiraiyaServer;
use super::truncate::{shorten_reason, warned_write_result};
use super::warnings_yaml::prepend_warnings_key;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_clone::{plan_clone, run_clone, CloneOptions, CloneReport};
use crate::cli::atlassian::helpers::create_client;

/// Parameters for the `jira_clone` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct JiraCloneParams {
    /// Key of the issue to clone (e.g. `PROJ-123`).
    pub key: String,
    /// The clone's summary, in place of the original's. Not with
    /// `summary_prefix`.
    #[serde(default)]
    pub summary: Option<String>,
    /// What the original's summary is prefixed with (default `CLONE - `);
    /// `""` keeps it as it is.
    #[serde(default)]
    pub summary_prefix: Option<String>,
    /// The project to clone into (default: the original's). The original's
    /// parent is not copied into another project.
    #[serde(default)]
    pub project: Option<String>,
    /// The clone's issue type (default: the original's).
    #[serde(default)]
    pub issue_type: Option<String>,
    /// Fields set on the clone (not its sub-tasks) over the copied values, by
    /// display name or ID, as `jira_create`'s `custom_fields` takes them. A
    /// `null` or `""` value clears the field, which leaves a copied value the
    /// target rejects out of the clone (and out of its sub-tasks' clones).
    #[serde(default)]
    pub custom_fields: Option<BTreeMap<String, serde_json::Value>>,
    /// Clone each sub-task under the clone.
    #[serde(default)]
    pub with_subtasks: bool,
    /// The type of the sub-tasks' clones: a sub-task type of the project the
    /// clone goes to (default: each original's, or the project's only
    /// sub-task type where it has none of that name). Needs `with_subtasks`.
    #[serde(default)]
    pub subtask_type: Option<String>,
    /// Fields set on each sub-task's clone over the copied values, as
    /// `custom_fields` are on the clone. The parent, project and type cannot
    /// be set this way. Needs `with_subtasks`.
    #[serde(default)]
    pub subtask_custom_fields: Option<BTreeMap<String, serde_json::Value>>,
    /// Copy each issue link to the clone.
    #[serde(default)]
    pub with_links: bool,
    /// Copy each attachment to the clone.
    #[serde(default)]
    pub with_attachments: bool,
    /// Return what would be created, linked and copied, and create nothing.
    #[serde(default)]
    pub dry_run: bool,
}

impl JiraCloneParams {
    /// The clone options the parameters give.
    fn options(&self) -> Result<CloneOptions> {
        Ok(CloneOptions {
            summary: self.summary.clone(),
            summary_prefix: self.summary_prefix.clone(),
            project: self.project.clone(),
            issue_type: self.issue_type.clone(),
            set_fields: set_fields(self.custom_fields.as_ref())?,
            with_subtasks: self.with_subtasks,
            subtask_type: self.subtask_type.clone(),
            subtask_fields: set_fields(self.subtask_custom_fields.as_ref())?,
            with_links: self.with_links,
            with_attachments: self.with_attachments,
        })
    }
}

/// The `NAME=VALUE` fields of `custom_fields` or `subtask_custom_fields`.
fn set_fields(
    fields: Option<&BTreeMap<String, serde_json::Value>>,
) -> Result<Vec<(String, serde_norway::Value)>> {
    fields
        .into_iter()
        .flatten()
        .map(|(name, value)| Ok((name.clone(), serde_norway::to_value(value)?)))
        .collect() // patchcov: coverage ignore-line reason="a JSON value always converts to YAML"
}

/// Plans the clone and returns the dry run's preview or, having cloned, the
/// report, each with the warnings in it.
async fn jira_clone_yaml(client: &AtlassianClient, params: &JiraCloneParams) -> Result<String> {
    let call = TaskCall::current();
    let options = params.options()?;
    // Planning only reads, so a cancel there drops it and creates nothing.
    // Boxed, to keep the future its callers hold small.
    let plan = call
        .read_before_submitting(Box::pin(plan_clone(client, &params.key, &options)))
        .await?;
    for warning in &plan.warnings {
        tracing::warn!("{warning}");
    }
    if params.dry_run {
        return plan.dry_run_yaml();
    }
    let report = run_clone(client, plan).await?;
    call.record(report.progress());
    report_yaml(report)
}

/// `report` as YAML, its warnings listed first as every MCP result lists them,
/// so that the response cap can cut them and keep what was made and what failed
/// (see [`warned_write_result`]), each failure no longer than
/// [`shorten_reason`] leaves it.
fn report_yaml(mut report: CloneReport) -> Result<String> {
    report.failed.iter_mut().for_each(shorten_reason);
    let warnings = std::mem::take(&mut report.warnings);
    report
        .to_yaml()
        .map(|yaml| prepend_warnings_key(&warnings, yaml))
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_clone_tool_router` fn.
#[tool_router(router = jira_clone_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: clone a JIRA issue.
    #[tool(
        description = "Clone a JIRA issue (`key`). The clone gets the fields the target's create \
                       screen accepts, as a `jira_read` `all_fields` document given to \
                       `jira_create` would: description, labels, priority, assignee, reporter \
                       (with the Modify Reporter permission), parent and custom fields; each \
                       field that cannot be copied is named under `warnings`. Its summary is the \
                       original's prefixed with `summary_prefix` (default `CLONE - `, `\"\"` for \
                       none), or `summary`. `project` and `issue_type` change where it goes and \
                       what it is; `custom_fields` sets fields over the copied values (`null` \
                       clears one, on the sub-tasks' clones too). The clone is linked to the \
                       original with a `Cloners` link. `with_subtasks` clones each sub-task \
                       under the clone, of the type `subtask_type` names (default: the \
                       original's, or the project's only sub-task type where it has none of \
                       that name, which is warned of), with `subtask_custom_fields` set on \
                       each, `with_links` makes each issue link but `Cloners` ones \
                       again with the clone in the original's place (a link between two issues \
                       being cloned joins their clones), `with_attachments` copies each \
                       attachment. Comments, worklogs, history, watchers, votes and remote links \
                       are never copied. Everything is checked first, types, parents and required fields too (an \
                       empty required field stops the clone; `custom_fields` gives the \
                       sub-tasks' clones no value, `subtask_custom_fields` does): a \
                       clone that would be a sub-task or an epic cannot take `with_subtasks`, \
                       and a sub-task needs a standard parent in its project (set or remove the \
                       copied one with `custom_fields` `parent`). A failure after the clone \
                       is created (a sub-task, a link, an attachment) does not stop the rest and \
                       is listed under `failed`, which comes first: check it, as the result is \
                       not an error. Returns YAML: each clone's `original`, `key`, `self_url`, \
                       `links` and `attachments`. \
                       `dry_run: true` returns the create requests, links and attachments \
                       instead, creating nothing. Mirrors `jiraiya jira clone`.",
        annotations(
            title = "Clone Jira issue",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_clone(
        &self,
        Parameters(params): Parameters<JiraCloneParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            jira_clone_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        Ok(warned_write_result(params.dry_run, yaml))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_clone::test_mocks::mount_plain_clone;
    use crate::mcp::truncate::capping::{cap_responses_at, cut_answer};
    use crate::test_support::atlassian_env::AtlassianEnvGuard;
    use wiremock::matchers::{path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap()
    }

    fn params(json: serde_json::Value) -> JiraCloneParams {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn the_parameters_give_the_options() {
        let options = params(serde_json::json!({
            "key": "PROJ-1",
            "summary": "New",
            "project": "OTHER",
            "issue_type": "Bug",
            "custom_fields": {"Story Points": 3, "Fix versions": null},
            "with_subtasks": true,
            "subtask_type": "Sub-task",
            "subtask_custom_fields": {"Team": "Red"},
            "with_links": true,
            "with_attachments": true
        }))
        .options()
        .unwrap();
        assert_eq!(options.summary.as_deref(), Some("New"));
        assert_eq!(options.summary_prefix, None);
        assert_eq!(options.project.as_deref(), Some("OTHER"));
        assert_eq!(options.issue_type.as_deref(), Some("Bug"));
        assert_eq!(
            options.set_fields,
            vec![
                ("Fix versions".to_string(), serde_norway::Value::Null),
                ("Story Points".to_string(), 3.into()),
            ]
        );
        assert!(options.with_subtasks && options.with_links && options.with_attachments);
        assert_eq!(options.subtask_type.as_deref(), Some("Sub-task"));
        assert_eq!(
            options.subtask_fields,
            vec![("Team".to_string(), "Red".into())]
        );
    }

    #[test]
    fn only_the_key_is_required() {
        let params = params(serde_json::json!({"key": "PROJ-1"}));
        let options = params.options().unwrap();
        assert!(options.set_fields.is_empty() && options.subtask_fields.is_empty());
        assert!(!params.dry_run && !options.with_subtasks);
    }

    #[tokio::test]
    async fn a_dry_run_returns_the_preview() {
        let server = MockServer::start().await;
        mount_plain_clone(&server, 500, 500).await;

        let yaml = jira_clone_yaml(
            &client(&server),
            &params(serde_json::json!({"key": "PROJ-1", "dry_run": true})),
        )
        .await
        .unwrap();

        assert!(yaml.contains("dry_run: true"), "{yaml}");
        assert!(yaml.contains("inward: <clone of PROJ-1>"), "{yaml}");
    }

    #[tokio::test]
    async fn the_warnings_are_in_the_result() {
        let server = MockServer::start().await;
        // A parent, which the create screen has no field for.
        Mock::given(path("/rest/api/3/issue/PROJ-1"))
            .and(query_param("fields", "*all"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-1",
                "fields": {
                    "summary": "Original",
                    "issuetype": {"name": "Task"},
                    "parent": {"key": "PROJ-9"}
                }
            })))
            .with_priority(1)
            .mount(&server)
            .await;
        mount_plain_clone(&server, 500, 500).await;

        let yaml = jira_clone_yaml(
            &client(&server),
            &params(serde_json::json!({
                "key": "PROJ-1", "dry_run": true, "custom_fields": {"Summary": "Another"}
            })),
        )
        .await
        .unwrap();

        // The summary `custom_fields` replaces is not among them (issue #507).
        let preview: serde_json::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(
            preview["warnings"],
            serde_json::json!([
                "PROJ-1: `parent` is not set, as the create screen of PROJ Task does not have it"
            ]),
            "{yaml}"
        );
        assert!(yaml.contains("summary: Another"), "{yaml}");
    }

    #[tokio::test]
    async fn a_decimal_field_value_is_refused_before_anything_is_created() {
        // Issue #575.
        let server = MockServer::start().await;
        let mut screen = crate::test_support::number_like_names_screen();
        screen["summary"] = serde_json::json!({"name": "Summary", "schema": {"type": "string"}});
        crate::test_support::mount_create_screen(&server, "PROJ", "Task", screen).await;
        mount_plain_clone(&server, 201, 201).await;

        let err = jira_clone_yaml(
            &client(&server),
            &params(serde_json::json!({
                "key": "PROJ-1", "custom_fields": {"Fix versions": [2.10]}
            })),
        )
        .await
        .unwrap_err();

        assert!(
            format!("{err:#}")
                .contains("the number 2.1 for field 'Fix versions' must be written in quotes"),
            "{err:#}"
        );
        let requests = server.received_requests().await.unwrap();
        assert!(
            requests.iter().all(|r| r.method.as_str() == "GET"),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn a_field_given_twice_is_refused_before_anything_is_created() {
        // Issue #599.
        let server = MockServer::start().await;
        let mut screen = crate::test_support::typed_values_screen();
        screen["summary"] = serde_json::json!({"name": "Summary", "schema": {"type": "string"}});
        crate::test_support::mount_create_screen(&server, "PROJ", "Task", screen).await;
        mount_plain_clone(&server, 201, 201).await;

        let err = jira_clone_yaml(
            &client(&server),
            &params(serde_json::json!({
                "key": "PROJ-1", "custom_fields": {"Points": 5, "customfield_1": 8}
            })),
        )
        .await
        .unwrap_err();

        assert!(
            format!("{err:#}")
                .contains("`Points` and `customfield_1` both set field 'Points' (customfield_1)"),
            "{err:#}"
        );
        let requests = server.received_requests().await.unwrap();
        assert!(
            requests.iter().all(|r| r.method.as_str() == "GET"),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn a_clone_returns_the_report_with_its_failures() {
        let server = MockServer::start().await;
        mount_plain_clone(&server, 201, 404).await;

        let yaml = jira_clone_yaml(
            &client(&server),
            &params(serde_json::json!({"key": "PROJ-1", "summary_prefix": "Copy: "})),
        )
        .await
        .unwrap();

        assert!(yaml.contains("key: PROJ-10"), "{yaml}");
        assert!(yaml.contains("failed:"), "{yaml}");
        let created: Vec<serde_json::Value> = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/rest/api/3/issue")
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        assert_eq!(created[0]["fields"]["summary"], "Copy: Original");
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // env lock held across await on a single-thread runtime
    async fn the_handler_clones_with_the_configured_credentials() {
        use crate::atlassian::auth::{
            ATLASSIAN_API_TOKEN, ATLASSIAN_EMAIL, ATLASSIAN_INSTANCE_URL,
        };
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let server = MockServer::start().await;
        mount_plain_clone(&server, 201, 201).await;
        std::env::set_var(ATLASSIAN_INSTANCE_URL, server.uri());
        std::env::set_var(ATLASSIAN_EMAIL, "user@test.com");
        crate::test_support::redirect_home();
        std::env::set_var(ATLASSIAN_API_TOKEN, "fake-token");

        let result = JiraiyaServer::new()
            .jira_clone(Parameters(params(serde_json::json!({"key": "PROJ-1"}))))
            .await;

        std::env::remove_var(ATLASSIAN_INSTANCE_URL);
        std::env::remove_var(ATLASSIAN_EMAIL);
        crate::test_support::restore_home();
        std::env::remove_var(ATLASSIAN_API_TOKEN);
        let result = result.unwrap();
        assert!(!result.is_error.unwrap_or(false));
        let text = serde_json::to_string(&result.content).unwrap();
        assert!(text.contains("key: PROJ-10"), "{text}");
    }

    /// Issue rust-works/jiraiya#636: the cap cuts the warnings, never the keys
    /// of the clones or what failed.
    #[tokio::test(flavor = "current_thread")]
    async fn a_capped_clone_keeps_the_clones_and_what_failed() {
        let server = MockServer::start().await;
        // A parent, which the create screen has no field for, so a warning.
        Mock::given(path("/rest/api/3/issue/PROJ-1"))
            .and(query_param("fields", "*all"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-1",
                "fields": {
                    "summary": "Original",
                    "issuetype": {"name": "Task"},
                    "parent": {"key": "PROJ-9"}
                }
            })))
            .with_priority(1)
            .mount(&server)
            .await;
        // The link to the original is refused.
        mount_plain_clone(&server, 201, 404).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let _cap = cap_responses_at(20);
        let tool = JiraiyaServer::new();

        let result = tool
            .jira_clone(Parameters(params(serde_json::json!({"key": "PROJ-1"}))))
            .await
            .unwrap();
        let answer = cut_answer(&result);
        let record = answer.strip_prefix("\n\n[output truncated]\n").unwrap();
        assert!(record.starts_with("failed:\n"), "{answer}");
        assert!(record.contains("was not made"), "{answer}");
        assert!(record.contains("key: PROJ-10\n"), "{answer}");

        // A dry run creates nothing, so it is capped like any answer.
        let result = tool
            .jira_clone(Parameters(params(
                serde_json::json!({"key": "PROJ-1", "dry_run": true}),
            )))
            .await
            .unwrap();
        let preview = cut_answer(&result);
        assert!(!preview.contains("clones:"), "{preview}");
    }
}
