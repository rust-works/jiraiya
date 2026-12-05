//! MCP tool handlers for creating, updating and deleting Confluence spaces.
//!
//! `confluence_space_create`, `confluence_space_update` and
//! `confluence_space_delete` mirror `jiraiya confluence space create|update|delete`.

use std::time::Duration;

use anyhow::Result;
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::{Deserialize, Serialize};

use crate::atlassian::confluence_api::{
    ConfluenceApi, NewSpace, SpaceUpdateInput, LONG_TASK_WAIT_INTERVAL, SPACE_DELETE_CONSEQUENCES,
};
use crate::atlassian::confluence_types::{ConfluenceLongTask, SavedSpace};
use crate::cli::atlassian::helpers::create_client;
use crate::data::yaml::to_yaml;

use super::cancel::{tool_error_or_cancelled, TaskCall};
use super::confluence_tools::MCP_LONG_TASK_WAIT_TIMEOUT;
use super::dry_run::{dry_run_no_change_yaml, dry_run_outcome_yaml};
use super::server::JiraiyaServer;
use super::truncate::{build_record_result, build_truncated_result, shorten_reason, write_result};

/// Parameters for the `confluence_space_create` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceSpaceCreateParams {
    /// Key for the new space: 1-255 ASCII letters and digits (e.g. `ENG`).
    pub key: String,
    /// Display name for the new space (at most 200 characters).
    pub name: String,
    /// Optional plain-text description for the new space.
    #[serde(default)]
    pub description: Option<String>,
    /// Create a private space visible only to the caller. Defaults to `false`
    /// (the site's default space permissions).
    #[serde(default)]
    pub private: bool,
    /// Validate the key and name, check that no visible space uses the key, and
    /// return the request that would be sent (`outcome`, method, path, body)
    /// without creating the space. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_space_update` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceSpaceUpdateParams {
    /// Space key (e.g. `ENG`) or space ID (all digits).
    pub space: String,
    /// Updated display name for the space (at most 200 characters). Omit to
    /// keep the current name.
    #[serde(default)]
    pub name: Option<String>,
    /// Updated plain-text description for the space; pass `""` to clear an
    /// existing description, or omit to keep the current description.
    #[serde(default)]
    pub description: Option<String>,
    /// ID of a published page in the space to set as its homepage. Omit to keep
    /// the current homepage.
    #[serde(default)]
    pub homepage_id: Option<String>,
    /// Send the `PUT` request even when the space already holds the requested
    /// name, description and homepage. Defaults to `false`.
    #[serde(default)]
    pub allow_unchanged: bool,
    /// Read the space, validate any new homepage, and return the request that
    /// would be sent (`outcome`, method, path, body), or `changed: false` when
    /// nothing differs, without updating the space. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

impl ConfluenceSpaceUpdateParams {
    fn input(&self) -> SpaceUpdateInput {
        SpaceUpdateInput {
            name: self.name.clone(),
            description: self.description.clone(),
            homepage_id: self.homepage_id.clone(),
        }
    }
}

/// Parameters for the `confluence_space_delete` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceSpaceDeleteParams {
    /// Space key (e.g. `ENG`) or space ID (all digits) to permanently delete.
    pub space: String,
    /// Must be `true` to authorise permanently deleting the space and all its
    /// content. Not needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// Read the space and return the `DELETE` request that would be sent
    /// (`outcome`, method, path) without deleting anything (and without
    /// requiring `confirm`). Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
    /// Wait up to 60 s for the background space-deletion task to finish and
    /// verify the space is gone. Defaults to `true`; `false` returns `task_id`
    /// immediately for `confluence_long_task_status`.
    #[serde(default)]
    pub wait: Option<bool>,
}

/// Result returned when `confluence_space_update` skips an unchanged write.
#[derive(Serialize)]
struct UnchangedSpaceResult {
    changed: bool,
    message: String,
    #[serde(flatten)]
    space: SavedSpace,
}

/// Result returned by `confluence_space_delete` once the deletion task starts.
#[derive(Serialize)]
struct SpaceDeleteResult {
    /// Long-running task ID, for `confluence_long_task_status`.
    task_id: String,
    /// Key of the space being deleted.
    key: String,
    /// ID of the space being deleted.
    id: String,
    /// Display name of the space being deleted.
    name: String,
    /// Whether the space was confirmed gone after the task finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    deleted: Option<bool>,
    /// Why the task failed, left the space behind, or stopped waiting.
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<String>,
    /// Finished task details. Last so any response-size truncation cuts it
    /// alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    task: Option<ConfluenceLongTask>,
}

/// Builds a `ConfluenceApi` from the call's credentials.
fn api() -> Result<ConfluenceApi> {
    let (client, _url) = create_client()?;
    Ok(ConfluenceApi::new(client))
}

/// Fails unless `confluence_space_delete` was confirmed or is a dry run.
fn check_delete_confirmed(params: &ConfluenceSpaceDeleteParams) -> Result<()> {
    if !params.confirm && !params.dry_run {
        anyhow::bail!(
            "confluence_space_delete permanently deletes a space: pass `confirm: true` to \
             proceed. {SPACE_DELETE_CONSEQUENCES} `dry_run: true` previews what would be deleted."
        );
    }
    Ok(())
}

/// Runs `confluence_space_create`.
async fn run_space_create(
    api: &ConfluenceApi,
    params: &ConfluenceSpaceCreateParams,
    call: &TaskCall,
) -> Result<String> {
    let new = api
        .check_new_space(
            &params.key,
            &params.name,
            params.description.as_deref(),
            params.private,
        )
        .await?;
    if params.dry_run {
        let kind = if new.private {
            "private space"
        } else {
            "space"
        };
        return dry_run_outcome_yaml(
            format!("Would create {kind} {:?} (key {}).", new.name, new.key),
            "POST",
            NewSpace::PATH.to_string(),
            Some(new.body()),
        );
    }
    call.check_not_cancelled()?;
    let saved = api.create_space(&new).await?;
    call.record(format!(
        "Created space {} (ID {})",
        saved.space.key, saved.space.id
    ));
    to_yaml(&saved)
}

/// Runs `confluence_space_update` after `input` has been validated.
async fn run_space_update(
    api: &ConfluenceApi,
    params: &ConfluenceSpaceUpdateParams,
    input: &SpaceUpdateInput,
    call: &TaskCall,
) -> Result<String> {
    let plan = api
        .plan_space_update(&params.space, input, params.allow_unchanged)
        .await?;
    if params.dry_run {
        if plan.unchanged {
            return dry_run_no_change_yaml(plan.dry_run_unchanged_message());
        }
        return dry_run_outcome_yaml(
            format!(
                "Would update space {} ({}).",
                plan.current.space.key, plan.current.space.name
            ),
            "PUT",
            plan.path()?,
            Some(plan.body()),
        );
    }
    if plan.unchanged {
        return to_yaml(&UnchangedSpaceResult {
            changed: false,
            message: plan.unchanged_message(),
            space: plan.current,
        });
    }
    call.check_not_cancelled()?;
    let saved = api.send_space_update(&plan).await?;
    call.record(format!("Updated space {}", saved.space.key));
    to_yaml(&saved)
}

/// Runs `confluence_space_delete` after `confirm` has been checked.
async fn run_space_delete(
    api: &ConfluenceApi,
    params: &ConfluenceSpaceDeleteParams,
    wait: Option<(Duration, Duration)>,
    call: &TaskCall,
) -> Result<String> {
    let plan = api.plan_space_delete(&params.space).await?;
    if params.dry_run {
        return dry_run_outcome_yaml(
            format!(
                "Would permanently delete {}. {SPACE_DELETE_CONSEQUENCES}",
                plan.named()
            ),
            "DELETE",
            plan.path()?,
            None,
        );
    }
    call.check_not_cancelled()?;
    let task_id = api.send_space_delete(&plan).await?;
    call.record(format!(
        "Started deleting {} as Confluence task {task_id}",
        plan.named()
    ));
    let (task, deleted, mut failure) = match wait {
        Some((interval, timeout)) => {
            call.announce(format!(
                "Confluence space deletion task {task_id} started; waiting for it. Cancelling \
                 stops the wait, not the deletion: `confluence_long_task_status` reads it."
            ))
            .await;
            let waited = async {
                let task = api.wait_for_long_task(&task_id, interval, timeout).await?;
                let shortfall = api.check_space_deleted(&plan, &task, interval).await;
                anyhow::Ok((task, shortfall))
            };
            match call.unless_cancelled(waited).await {
                Some(Ok((task, shortfall))) => (Some(task), Some(shortfall.is_none()), shortfall),
                None => (
                    None,
                    None,
                    Some(call.stopped_waiting(
                        "Confluence",
                        "confluence_long_task_status",
                        &task_id,
                    )),
                ),
                Some(Err(e)) => (
                    None,
                    None,
                    Some(format!(
                        "Deleting {} was started, but waiting for it failed: {e:#}. It may \
                         still be running: check it with `confluence_long_task_status`.",
                        plan.named()
                    )),
                ),
            }
        }
        None => (None, None, None),
    };
    failure.iter_mut().for_each(shorten_reason);
    to_yaml(&SpaceDeleteResult {
        task_id,
        key: plan.space.space.key,
        id: plan.space.space.id,
        name: plan.space.space.name,
        deleted,
        failure,
        task,
    })
}

/// Wraps the YAML output of `confluence_space_delete`, protecting the core
/// task/space fields from response truncation.
fn space_delete_result(dry_run: bool, yaml: String) -> CallToolResult {
    if dry_run {
        return build_truncated_result(yaml);
    }
    let record = yaml.find("\ntask:\n").map_or(yaml.len(), |at| at + 1);
    build_record_result(yaml, 0..record)
}

#[allow(missing_docs)] // #[tool_router] generates a pub `confluence_space_tool_router` fn.
#[tool_router(router = confluence_space_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: create a Confluence space.
    #[tool(
        description = "Create a Confluence space (`POST /wiki/api/v2/spaces`). `key` uses 1-255 \
                       ASCII letters and digits (e.g. `ENG`), and `name` allows at most 200 \
                       characters. Optional `description` sets a plain-text description, and \
                       `private: true` restricts the new space to the caller instead of applying \
                       the site's default space permissions. Checks that no visible space \
                       already holds `key` before sending. Set `dry_run: true` to validate and \
                       return the request that would be sent without creating the space. \
                       Returns YAML `{id, key, name, type, status, homepageId, description, \
                       url}`. Confluence Cloud only. Mirrors `jiraiya confluence space create` \
                       (and `--dry-run`).",
        annotations(
            title = "Create Confluence space",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_space_create(
        &self,
        Parameters(params): Parameters<ConfluenceSpaceCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            NewSpace::validate_input(&params.key, &params.name)?;
            run_space_create(&api()?, &params, &TaskCall::current()).await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: update a Confluence space's name, description or homepage.
    #[tool(
        description = "Update a Confluence space's `name`, plain-text `description` (pass `\"\"` \
                       to clear it) or `homepage_id` (`PUT /wiki/rest/api/space/{spaceKey}`). \
                       Reads the space first so any omitted field keeps its current value, and \
                       validates that a new `homepage_id` is a published (`current`) page in \
                       that space. Returns `{changed: false, ...}` without sending a request \
                       when the space already holds the requested values, unless \
                       `allow_unchanged: true`. Set `dry_run: true` to read the space and return \
                       the request that would be sent without updating it. Confluence Cloud \
                       only. Mirrors `jiraiya confluence space update` (and `--dry-run`).",
        annotations(
            title = "Update Confluence space",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_space_update(
        &self,
        Parameters(params): Parameters<ConfluenceSpaceUpdateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let input = params.input();
            input.validate()?;
            run_space_update(&api()?, &params, &input, &TaskCall::current()).await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: permanently delete a Confluence space.
    #[tool(
        description = "Permanently delete a Confluence space (`DELETE \
                       /wiki/rest/api/space/{spaceKey}`). Confluence deletes spaces permanently \
                       without sending them to the trash: every page, blog post, folder, comment \
                       and attachment in the space is lost and cannot be restored. Ask the user \
                       before deleting. Requires `confirm: true`. Set `dry_run: true` (no \
                       `confirm` needed) first to read the space and return what would be \
                       deleted. Space deletion runs as a long-running task: returns YAML \
                       `{task_id, key, id, name, deleted, failure, task}` after waiting up to \
                       60 s (`wait: false` returns immediately; check progress with \
                       `confluence_long_task_status`). Confluence Cloud only. Mirrors \
                       `jiraiya confluence space delete --force` (and `--dry-run`).",
        annotations(
            title = "Delete Confluence space",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_space_delete(
        &self,
        Parameters(params): Parameters<ConfluenceSpaceDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            check_delete_confirmed(&params)?;
            let wait = params
                .wait
                .unwrap_or(true)
                .then_some((LONG_TASK_WAIT_INTERVAL, MCP_LONG_TASK_WAIT_TIMEOUT));
            run_space_delete(&api()?, &params, wait, &TaskCall::current()).await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        Ok(space_delete_result(params.dry_run, yaml))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::{json, Value};
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::auth::test_util::EnvGuard;
    use crate::atlassian::client::AtlassianClient;

    const FAST: Option<(Duration, Duration)> =
        Some((Duration::from_millis(1), Duration::from_secs(5)));

    fn mock_api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "token").unwrap())
    }

    fn text(result: &CallToolResult) -> String {
        result
            .content
            .iter()
            .map(|content| content.as_text().unwrap().text.clone())
            .collect::<Vec<_>>()
            .join("\n")
    }

    async fn mount_eng_space(server: &MockServer, reads_before_404: Option<u64>) {
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .and(query_param("keys", "ENG"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "id": "98",
                    "key": "ENG",
                    "name": "Engineering",
                    "type": "global",
                    "status": "current",
                    "homepageId": "100"
                }]
            })))
            .mount(server)
            .await;
        let get = Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "98",
                "key": "ENG",
                "name": "Engineering",
                "type": "global",
                "status": "current",
                "homepageId": "100",
                "description": { "plain": { "value": "Docs", "representation": "plain" } },
                "_links": { "webui": "/spaces/ENG" }
            })));
        match reads_before_404 {
            Some(n) => {
                get.up_to_n_times(n).with_priority(1).mount(server).await;
                Mock::given(method("GET"))
                    .and(path("/wiki/api/v2/spaces/98"))
                    .respond_with(ResponseTemplate::new(404))
                    .mount(server)
                    .await;
            }
            None => get.mount(server).await,
        }
    }

    async fn delete_site(task: Value, reads_before_404: Option<u64>) -> MockServer {
        let server = MockServer::start().await;
        mount_eng_space(&server, reads_before_404).await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/rest/api/space/ENG"))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({ "id": "321" })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/longtask/321"))
            .respond_with(ResponseTemplate::new(200).set_body_json(task))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mcp_space_create_handles_dry_run_create_and_tool_entrypoint() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .and(query_param("keys", "OPS"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "results": [] })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/spaces"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "id": "99",
                "key": "OPS",
                "name": "Operations",
                "type": "personal",
                "status": "current",
                "homepageId": "200"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let guard = EnvGuard::take();
        let unauthed = guard.clear_credentials();
        let mcp = JiraiyaServer::new();
        let bad_before_creds = mcp
            .confluence_space_create(Parameters(ConfluenceSpaceCreateParams {
                key: "BAD-KEY".to_string(),
                name: "Operations".to_string(),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert!(
            bad_before_creds.message.contains("Invalid space key"),
            "{bad_before_creds:?}"
        );
        drop(unauthed);

        let _home = guard.set_credentials(&server.uri());

        let dry_public = mcp
            .confluence_space_create(Parameters(ConfluenceSpaceCreateParams {
                key: "OPS".to_string(),
                name: "Operations".to_string(),
                description: Some("Runbooks".to_string()),
                private: false,
                dry_run: true,
            }))
            .await
            .unwrap();
        assert!(
            text(&dry_public).contains("Would create space \"Operations\""),
            "{}",
            text(&dry_public)
        );

        let dry_private = mcp
            .confluence_space_create(Parameters(ConfluenceSpaceCreateParams {
                key: "OPS".to_string(),
                name: "Operations".to_string(),
                description: None,
                private: true,
                dry_run: true,
            }))
            .await
            .unwrap();
        assert!(
            text(&dry_private).contains("Would create private space"),
            "{}",
            text(&dry_private)
        );

        let created = mcp
            .confluence_space_create(Parameters(ConfluenceSpaceCreateParams {
                key: "OPS".to_string(),
                name: "Operations".to_string(),
                description: None,
                private: true,
                dry_run: false,
            }))
            .await
            .unwrap();
        assert!(text(&created).contains("key: OPS"), "{}", text(&created));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mcp_space_update_handles_refusal_dry_run_unchanged_and_write() {
        let mcp = JiraiyaServer::new();
        let bad = mcp
            .confluence_space_update(Parameters(ConfluenceSpaceUpdateParams {
                space: "ENG".to_string(),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert!(
            bad.message.contains("Give at least one field"),
            "{}",
            bad.message
        );

        let server = MockServer::start().await;
        mount_eng_space(&server, None).await;
        Mock::given(method("PUT"))
            .and(path("/wiki/rest/api/space/ENG"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": 98,
                "key": "ENG",
                "name": "Platform",
                "type": "global",
                "status": "current"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());

        for dry_run in [true, false] {
            let unchanged = mcp
                .confluence_space_update(Parameters(ConfluenceSpaceUpdateParams {
                    space: "ENG".to_string(),
                    name: Some("Engineering".to_string()),
                    dry_run,
                    ..Default::default()
                }))
                .await
                .unwrap();
            assert!(
                text(&unchanged).contains("changed: false"),
                "{}",
                text(&unchanged)
            );
        }

        let dry = mcp
            .confluence_space_update(Parameters(ConfluenceSpaceUpdateParams {
                space: "ENG".to_string(),
                name: Some("Platform".to_string()),
                dry_run: true,
                ..Default::default()
            }))
            .await
            .unwrap();
        assert!(text(&dry).contains("method: PUT"), "{}", text(&dry));

        let updated = mcp
            .confluence_space_update(Parameters(ConfluenceSpaceUpdateParams {
                space: "ENG".to_string(),
                name: Some("Platform".to_string()),
                ..Default::default()
            }))
            .await
            .unwrap();
        assert!(
            text(&updated).contains("name: Platform"),
            "{}",
            text(&updated)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mcp_space_delete_tool_requires_confirm_previews_and_deletes() {
        let server = delete_site(
            json!({
                "id": "321",
                "finished": true,
                "successful": true,
                "percentageComplete": 100
            }),
            Some(2),
        )
        .await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let mcp = JiraiyaServer::new();

        let unconfirmed = mcp
            .confluence_space_delete(Parameters(ConfluenceSpaceDeleteParams {
                space: "ENG".to_string(),
                confirm: false,
                dry_run: false,
                wait: None,
            }))
            .await
            .unwrap_err();
        assert!(
            unconfirmed.message.contains("confirm: true"),
            "{}",
            unconfirmed.message
        );

        let dry = mcp
            .confluence_space_delete(Parameters(ConfluenceSpaceDeleteParams {
                space: "ENG".to_string(),
                confirm: false,
                dry_run: true,
                wait: None,
            }))
            .await
            .unwrap();
        assert!(text(&dry).contains("method: DELETE"), "{}", text(&dry));

        let done = mcp
            .confluence_space_delete(Parameters(ConfluenceSpaceDeleteParams {
                space: "ENG".to_string(),
                confirm: true,
                dry_run: false,
                wait: None,
            }))
            .await
            .unwrap();
        let done = text(&done);
        assert!(done.contains("deleted: true"), "{done}");
        assert!(done.contains("321"), "{done}");
    }

    #[tokio::test]
    async fn mcp_space_delete_handles_no_wait_timeout_and_cancellation() {
        // Without waiting, returns the task ID immediately.
        let server = delete_site(json!({ "id": "321", "finished": false }), None).await;
        let no_wait = run_space_delete(
            &mock_api(&server),
            &ConfluenceSpaceDeleteParams {
                space: "ENG".to_string(),
                confirm: true,
                dry_run: false,
                wait: Some(false),
            },
            None,
            &TaskCall::with_token(CancellationToken::new()),
        )
        .await
        .unwrap();
        assert!(no_wait.contains("321"), "{no_wait}");
        assert!(!no_wait.contains("deleted:"), "{no_wait}");

        // Timed-out wait keeps `task_id` and sets `failure`.
        let timed_out_server = delete_site(json!({ "id": "321", "finished": false }), None).await;
        let timed_out = run_space_delete(
            &mock_api(&timed_out_server),
            &ConfluenceSpaceDeleteParams {
                space: "ENG".to_string(),
                confirm: true,
                dry_run: false,
                wait: Some(true),
            },
            Some((Duration::from_millis(1), Duration::ZERO)),
            &TaskCall::with_token(CancellationToken::new()),
        )
        .await
        .unwrap();
        assert!(timed_out.contains("321"), "{timed_out}");
        assert!(timed_out.contains("waiting for it failed"), "{timed_out}");

        // Pre-cancelled call sends no DELETE.
        let pre_server = delete_site(json!({ "id": "321", "finished": true }), None).await;
        let pre_token = CancellationToken::new();
        pre_token.cancel();
        let pre_err = run_space_delete(
            &mock_api(&pre_server),
            &ConfluenceSpaceDeleteParams {
                space: "ENG".to_string(),
                confirm: true,
                dry_run: false,
                wait: Some(true),
            },
            FAST,
            &TaskCall::with_token(pre_token),
        )
        .await
        .unwrap_err();
        assert!(
            pre_err.is::<crate::atlassian::interrupt::Cancelled>(),
            "{pre_err:#}"
        );

        // Cancelled while waiting reports that the task goes on.
        let wait_server = delete_site(json!({ "id": "321", "finished": false }), None).await;
        let token = CancellationToken::new();
        let wait = Some((Duration::from_millis(5), Duration::from_secs(30)));
        let wait_api = mock_api(&wait_server);
        let wait_params = ConfluenceSpaceDeleteParams {
            space: "ENG".to_string(),
            confirm: true,
            dry_run: false,
            wait: Some(true),
        };
        let wait_call = TaskCall::with_token(token.clone());
        let (yaml, ()) = tokio::join!(
            run_space_delete(&wait_api, &wait_params, wait, &wait_call),
            async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                token.cancel();
            }
        );
        let yaml = yaml.unwrap();
        assert!(yaml.contains("stopped waiting"), "{yaml}");
    }

    #[test]
    fn the_cap_cuts_only_the_task_of_a_space_delete() {
        use crate::mcp::truncate::capping::{cap_responses_at, cut_answer, texts};

        let _cap = cap_responses_at(4);
        let record = "task_id: \"321\"\nkey: ENG\nid: \"98\"\nname: Engineering\n";
        let yaml = format!("{record}task:\n  id: \"321\"\n");
        let answer = cut_answer(&space_delete_result(false, yaml));
        assert!(answer.starts_with(record), "{answer}");
        assert!(!answer.contains("task:\n"), "{answer}");
        assert_eq!(texts(&space_delete_result(false, record.into())), [record]);
        let preview = cut_answer(&space_delete_result(true, record.into()));
        assert!(preview.starts_with("task"), "{preview}");
        assert!(!preview.contains("Engineering"), "{preview}");
    }
}
