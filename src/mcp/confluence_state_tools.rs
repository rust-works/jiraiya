//! MCP tool handlers for Confluence page statuses and archiving.
//!
//! `confluence_status_get`, `confluence_status_list`, `confluence_status_set`
//! and `confluence_status_clear` mirror `jiraiya confluence status`, and
//! `confluence_archive` mirrors `jiraiya confluence archive`.

use std::time::Duration;

use anyhow::Result;
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::{Deserialize, Serialize};

use crate::atlassian::confluence_api::{
    ArchivePlan, AvailableState, ConfluenceApi, StateRequest, StateTarget, ARCHIVE_MCP,
    ARCHIVE_PATH, CANNOT_UNARCHIVE, LONG_TASK_WAIT_INTERVAL, STATE_MCP, STATUS_MCP,
};
use crate::atlassian::confluence_types::{ConfluenceContentType, ConfluenceLongTask};
use crate::cli::atlassian::helpers::create_client;
use crate::data::yaml::to_yaml;

use super::cancel::{tool_error_or_cancelled, TaskCall};
use super::confluence_tools::{
    change_result, on_editor_draft, warning_lines, MCP_LONG_TASK_WAIT_TIMEOUT,
};
use super::dry_run::{dry_run_no_change_yaml, dry_run_outcome_yaml};
use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::{build_record_result, build_truncated_result, shorten_reason};
use super::warnings_yaml::prepend_warnings_key;

/// Parameters for the `confluence_status_get` and `confluence_status_list`
/// tools.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceStatusTargetParams {
    /// Confluence page or blog post ID.
    pub id: String,
    /// The ID is a blog post's: a page's is then refused. Defaults to `false`,
    /// with which the ID may be either.
    #[serde(default)]
    pub blog: bool,
}

/// Parameters for the `confluence_status_set` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceStatusSetParams {
    /// Confluence page or blog post ID.
    pub id: String,
    /// The ID is a blog post's: a page's is then refused. Defaults to `false`,
    /// with which the ID may be either.
    #[serde(default)]
    pub blog: bool,
    /// Name of the status, such as `In progress`, matched ignoring case among
    /// those `confluence_status_list` returns. Give this or `state_id`.
    #[serde(default)]
    pub name: Option<String>,
    /// Colour of the status, as `#rrggbb`, with `name`: sets the status of that
    /// name and colour, which Confluence makes as a custom status of yours when
    /// there is none and the space allows it.
    #[serde(default)]
    pub color: Option<String>,
    /// ID of the status, as `confluence_status_list` returns it, instead of
    /// `name`.
    #[serde(default)]
    pub state_id: Option<i64>,
    /// Changes the status even though the page's draft in the Confluence editor
    /// differs from the page, which may discard unpublished changes it holds.
    /// Without it such a change (and its dry run) is refused. Defaults to
    /// `false`.
    #[serde(default)]
    pub overwrite_editor_draft: bool,
    /// When true, read the content and return the request that would be sent
    /// (`outcome`, method, path, body), or `changed: false` when it has the
    /// status already, without changing it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_status_clear` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceStatusClearParams {
    /// Confluence page or blog post ID.
    pub id: String,
    /// The ID is a blog post's: a page's is then refused. Defaults to `false`,
    /// with which the ID may be either.
    #[serde(default)]
    pub blog: bool,
    /// Must be `true` to confirm the removal; without it the tool refuses. Not
    /// needed with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// Removes the status even though the page's draft in the Confluence editor
    /// differs from the page, which may discard unpublished changes it holds.
    /// Without it such a removal (and its dry run) is refused. Defaults to
    /// `false`.
    #[serde(default)]
    pub overwrite_editor_draft: bool,
    /// When true, read the content and return the request that would be sent
    /// (`outcome`, method, path), or `changed: false` when it has no status,
    /// without removing anything (and without requiring `confirm`). Defaults to
    /// `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `confluence_archive` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluenceArchiveParams {
    /// IDs of the pages to archive.
    pub page_ids: Vec<String>,
    /// Must be `true` to confirm: jiraiya cannot unarchive a page. Not needed
    /// with `dry_run`. Defaults to `false`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, read the pages and return the request that would be sent
    /// (`outcome`, which lists what is directly under them, method, path,
    /// body), without archiving anything (and without requiring `confirm`).
    /// Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
    /// Wait up to 60 s for the archive task and include its result. Defaults to
    /// `true`; `false` returns the task ID for `confluence_long_task_status`.
    #[serde(default)]
    pub wait: Option<bool>,
}

/// Builds the YAML output for the `confluence_status_get` tool.
async fn status_get_yaml(
    api: &ConfluenceApi,
    params: &ConfluenceStatusTargetParams,
) -> Result<String> {
    let state = api
        .read_state(
            ConfluenceContentType::from_blog_flag(params.blog),
            &params.id,
            STATUS_MCP,
        )
        .await?;
    to_yaml(&state)
}

/// Builds the YAML output for the `confluence_status_list` tool.
async fn status_list_yaml(
    api: &ConfluenceApi,
    params: &ConfluenceStatusTargetParams,
) -> Result<String> {
    #[derive(Serialize)]
    struct Statuses {
        statuses: Vec<AvailableState>,
    }
    let statuses = api
        .list_available_states(
            ConfluenceContentType::from_blog_flag(params.blog),
            &params.id,
            STATUS_MCP,
        )
        .await?;
    to_yaml(&Statuses { statuses })
}

/// A change of status a tool call asks for.
struct StatusChangeCall<'a> {
    id: &'a str,
    blog: bool,
    /// `None` removes the status.
    request: Option<StateRequest>,
    overwrite_editor_draft: bool,
    dry_run: bool,
}

/// Plans and, unless it is a dry run, sends a change of status, and says what
/// was or would be done.
async fn change_status(
    api: &ConfluenceApi,
    asked: StatusChangeCall<'_>,
    call: &TaskCall,
) -> Result<String> {
    let change = api
        .plan_state_change(
            ConfluenceContentType::from_blog_flag(asked.blog),
            asked.id,
            asked.request.as_ref(),
            STATE_MCP,
            STATUS_MCP,
            on_editor_draft(asked.overwrite_editor_draft),
        )
        .await?;
    if asked.dry_run {
        if change.unchanged {
            return dry_run_no_change_yaml(change.nothing_to_do());
        }
        return dry_run_outcome_yaml(
            change.would(),
            change.method(),
            api.state_change_path(&change)?,
            change.target.as_ref().map(StateTarget::body),
        )
        .map(|preview| prepend_warnings_key(&change.warnings, preview));
    }
    if change.unchanged {
        return Ok(change.nothing_to_do());
    }
    call.check_not_cancelled()?;
    let now = api.send_state_change(&change).await?;
    Ok(format!(
        "{}{}",
        warning_lines(&change.warnings),
        change.done(now.as_ref())
    ))
}

/// Runs the `confluence_status_set` tool.
async fn run_status_set(
    api: &ConfluenceApi,
    params: &ConfluenceStatusSetParams,
    request: StateRequest,
) -> Result<String> {
    change_status(
        api,
        StatusChangeCall {
            id: &params.id,
            blog: params.blog,
            request: Some(request),
            overwrite_editor_draft: params.overwrite_editor_draft,
            dry_run: params.dry_run,
        },
        &TaskCall::current(),
    )
    .await
}

/// Runs the `confluence_status_clear` tool, once `confirm` is checked.
async fn run_status_clear(
    api: &ConfluenceApi,
    params: &ConfluenceStatusClearParams,
) -> Result<String> {
    change_status(
        api,
        StatusChangeCall {
            id: &params.id,
            blog: params.blog,
            request: None,
            overwrite_editor_draft: params.overwrite_editor_draft,
            dry_run: params.dry_run,
        },
        &TaskCall::current(),
    )
    .await
}

/// Fails unless a `confluence_status_clear` call is confirmed or a dry run.
fn check_clear_confirmed(params: &ConfluenceStatusClearParams) -> Result<()> {
    if !params.confirm && !params.dry_run {
        anyhow::bail!("confluence_status_clear removes a status: pass `confirm: true` to proceed.");
    }
    Ok(())
}

/// Fails unless a `confluence_archive` call is confirmed or a dry run.
fn check_archive_confirmed(params: &ConfluenceArchiveParams) -> Result<()> {
    if !params.confirm && !params.dry_run {
        anyhow::bail!(
            "confluence_archive archives pages: pass `confirm: true` to proceed. \
             {CANNOT_UNARCHIVE} `dry_run: true` says what is under the pages."
        );
    }
    Ok(())
}

/// The result of a `confluence_archive` call that started its task.
#[derive(Serialize)]
struct ArchiveResult {
    /// The long-running task, for `confluence_long_task_status`.
    task_id: String,
    /// The pages the task was asked to archive.
    page_ids: Vec<String>,
    /// Whether every page was read as archived after the task finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    archived: Option<bool>,
    /// Why the task did not archive every page, or why waiting for it failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<String>,
    /// The finished task. Last, so that the response cap cuts it alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    task: Option<ConfluenceLongTask>,
}

/// Runs the `confluence_archive` tool, once `confirm` is checked, waiting for
/// the task as `wait` says (`None` returns at once).
///
/// Once the task is started the result always carries `task_id`, with any
/// problem in `failure`.
async fn run_archive(
    api: &ConfluenceApi,
    params: &ConfluenceArchiveParams,
    wait: Option<(Duration, Duration)>,
    call: &TaskCall,
) -> Result<String> {
    let plan = api.plan_archive(&params.page_ids, ARCHIVE_MCP).await?;
    if params.dry_run {
        return archive_dry_run(&plan);
    }
    call.check_not_cancelled()?;
    let task_id = api.send_archive(&plan).await?;
    let (task, archived, mut failure) = match wait {
        Some((interval, timeout)) => {
            call.announce(format!(
                "Confluence archive task {task_id} started; waiting for it. Cancelling stops the \
                 wait, not the archive: `confluence_long_task_status` reads it."
            ))
            .await;
            let waited = async {
                let task = api.wait_for_long_task(&task_id, interval, timeout).await?;
                let left = api.not_archived(&plan.ids()).await;
                anyhow::Ok((task, left))
            };
            match call.unless_cancelled(waited).await {
                Some(Ok((task, left))) => {
                    let failure = plan.shortfall(&task, &left);
                    (Some(task), Some(left.is_empty()), failure)
                }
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
                        "The archive was started, but waiting for it failed: {e:#}. It may \
                         still be running: check it with `confluence_long_task_status`."
                    )),
                ),
            }
        }
        None => (None, None, None),
    };
    failure.iter_mut().for_each(shorten_reason);
    to_yaml(&ArchiveResult {
        task_id,
        page_ids: plan.ids().into_iter().map(str::to_string).collect(),
        archived,
        failure,
        task,
    })
}

/// The dry run of `plan`.
fn archive_dry_run(plan: &ArchivePlan) -> Result<String> {
    dry_run_outcome_yaml(
        format!("Would archive {}. {}", plan.named(), plan.consequences()),
        "POST",
        ARCHIVE_PATH.to_string(),
        Some(plan.body()?),
    )
}

/// The answer of `confluence_archive`, which the response cap never cuts but
/// for the `task` of a finished archive.
fn archive_result(dry_run: bool, yaml: String) -> CallToolResult {
    if dry_run {
        return build_truncated_result(yaml);
    }
    let record = yaml.find("\ntask:\n").map_or(yaml.len(), |at| at + 1);
    build_record_result(yaml, 0..record)
}

/// A Confluence API over a client made from the call's credentials.
fn api() -> Result<ConfluenceApi> {
    let (client, _url) = create_client()?;
    Ok(ConfluenceApi::new(client))
}

#[allow(missing_docs)] // #[tool_router] generates a pub `confluence_state_tool_router` fn.
#[tool_router(router = confluence_state_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: show the status of a Confluence page or blog post.
    #[tool(
        description = "Show the status of a Confluence page or blog post: the coloured label \
                       beside its title, which Confluence's API calls its content state. Returns \
                       YAML {id, type, title, content_status (`current`, `draft` or \
                       `archived`), status: {id, name, color} or null, last_updated}. With \
                       `blog: true` the ID must be a blog post's. Confluence Cloud only. \
                       Mirrors `jiraiya confluence status get`.",
        annotations(
            title = "Show Confluence page status",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_status_get(
        &self,
        Parameters(params): Parameters<ConfluenceStatusTargetParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async { status_get_yaml(&api()?, &params).await })
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list the statuses available on a Confluence page or blog post.
    #[tool(
        description = "List the statuses that can be set on a published Confluence page or blog \
                       post: those its space suggests, then your own custom ones, of which \
                       Confluence gives only the three published last. Returns YAML {statuses: \
                       [{id, name, color, source: `space` or `custom`}]}. Needs permission to \
                       edit the content. Confluence Cloud only. Mirrors \
                       `jiraiya confluence status list`.",
        annotations(
            title = "List available Confluence page statuses",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_status_list(
        &self,
        Parameters(params): Parameters<ConfluenceStatusTargetParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async { status_list_yaml(&api()?, &params).await })
            .await
            .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: set the status of a Confluence page or blog post.
    #[tool(
        description = "Set or change the status of a published Confluence page or blog post. \
                       Name one `confluence_status_list` returns, by `name` (ignoring case) or \
                       `state_id`; `name` with `color` (`#rrggbb`) sets the status of that name \
                       and colour, which Confluence makes as a custom status of yours when \
                       there is none and the space allows it, so use `color` only to make one \
                       or to choose between two of a name. Confluence publishes a new version, \
                       with the same body, so a document read earlier is out of date for a \
                       write. Content that has the status already is left as it is. A change to \
                       a page whose draft in the Confluence editor differs from it, and may \
                       hold unpublished changes, is refused, dry run included, unless \
                       `overwrite_editor_draft: true` (ask the user first). Set `dry_run: true` \
                       to read the content and return the request that would be sent without \
                       changing it. Confluence Cloud only. Mirrors \
                       `jiraiya confluence status set` (and `--dry-run`).",
        annotations(
            title = "Set Confluence page status",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_status_set(
        &self,
        Parameters(params): Parameters<ConfluenceStatusSetParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = (async {
            // Checked before any credential is read or request sent.
            let request = StateRequest::from_parts(
                params.name.as_deref(),
                params.color.as_deref(),
                params.state_id,
                STATE_MCP,
            )?;
            run_status_set(&api()?, &params, request).await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        Ok(change_result(params.dry_run, text))
    }

    /// Tool: remove the status of a Confluence page or blog post.
    #[tool(
        description = "Remove the status of a published Confluence page or blog post. Requires \
                       `confirm: true`. Confluence publishes a new version, with the same body. \
                       Content without a status is left as it is. A removal from a page whose \
                       draft in the Confluence editor differs from it, and may hold unpublished \
                       changes, is refused, dry run included, unless \
                       `overwrite_editor_draft: true` (ask the user first). Set `dry_run: true` \
                       (no `confirm` needed) to read the content and return the request that \
                       would be sent without removing anything. Confluence Cloud only. Mirrors \
                       `jiraiya confluence status clear --force` (and `--dry-run`).",
        annotations(
            title = "Remove Confluence page status",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn confluence_status_clear(
        &self,
        Parameters(params): Parameters<ConfluenceStatusClearParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = (async {
            check_clear_confirmed(&params)?;
            run_status_clear(&api()?, &params).await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        Ok(change_result(params.dry_run, text))
    }

    /// Tool: archive Confluence pages.
    #[tool(
        description = "Archive current Confluence pages. jiraiya cannot unarchive a page, as \
                       Atlassian publishes no API for it: ask the user before archiving; a page \
                       is restored in Confluence. Requires `confirm: true`. Several pages in one \
                       call need Confluence Premium or Enterprise: otherwise give one. Pages and \
                       folders under an archived page that are not in `page_ids` are not \
                       archived but stay current and move up: set \
                       `dry_run: true` (no `confirm` needed) first, whose `outcome` lists those \
                       directly under each page. The archive is a long-running task: returns \
                       YAML {task_id, page_ids} plus, when `wait` (default true, up to 60 s), \
                       `archived` (whether every page then read as archived), the finished \
                       `task` and any `failure`. Not offered on the Confluence Free plan; \
                       Confluence Cloud only. Mirrors `jiraiya confluence archive --force` \
                       (and `--dry-run`).",
        annotations(
            title = "Archive Confluence pages",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_archive(
        &self,
        Parameters(params): Parameters<ConfluenceArchiveParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            check_archive_confirmed(&params)?;
            let wait = params
                .wait
                .unwrap_or(true)
                .then_some((LONG_TASK_WAIT_INTERVAL, MCP_LONG_TASK_WAIT_TIMEOUT));
            run_archive(&api()?, &params, wait, &TaskCall::current()).await
        })
        .await
        .map_err(tool_error_or_cancelled)?;
        Ok(archive_result(params.dry_run, yaml))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::{json, Value};
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::auth::test_util::EnvGuard;
    use crate::test_support::{
        in_progress_state, mount_available_states, mount_children, mount_content_state,
        mount_editor_draft, mount_state_page, paragraph_body, sent_requests,
    };

    const STATE_PATH: &str = "/wiki/rest/api/content/123/state";

    fn text(result: &CallToolResult) -> String {
        result
            .content
            .iter()
            .map(|content| content.as_text().unwrap().text.clone())
            .collect::<Vec<_>>()
            .join("\n")
    }

    async fn site(state: Value) -> MockServer {
        let server = MockServer::start().await;
        mount_state_page(&server, "pages", "123", "current").await;
        mount_content_state(&server, "123", state).await;
        mount_available_states(&server, "123").await;
        server
    }

    /// A site holding current page 1, which reads as archived once it has been
    /// read once, with an archive task `task`.
    async fn archive_site(task: Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "1", "title": "Plan", "status": "current"
            })))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        mount_state_page(&server, "pages", "1", "archived").await;
        mount_children(&server, "1", &["2"]).await;
        Mock::given(method("POST"))
            .and(path(ARCHIVE_PATH))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({"id": "9"})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/longtask/9"))
            .respond_with(ResponseTemplate::new(200).set_body_json(task))
            .mount(&server)
            .await;
        server
    }

    fn finished() -> Value {
        json!({"id": "9", "finished": true, "successful": true, "percentageComplete": 100})
    }

    fn archive_params(dry_run: bool) -> ConfluenceArchiveParams {
        ConfluenceArchiveParams {
            page_ids: vec!["1".to_string()],
            confirm: !dry_run,
            dry_run,
            wait: None,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn status_get_and_list_answer_in_yaml() {
        let server = site(in_progress_state()).await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let target = || {
            Parameters(ConfluenceStatusTargetParams {
                id: "123".to_string(),
                blog: false,
            })
        };
        let got = JiraiyaServer::new()
            .confluence_status_get(target())
            .await
            .unwrap();
        assert!(
            text(&got).contains("status:\n  id: 11\n  name: In progress"),
            "{}",
            text(&got)
        );
        let listed = JiraiyaServer::new()
            .confluence_status_list(target())
            .await
            .unwrap();
        assert!(text(&listed).contains("statuses:"), "{}", text(&listed));
        assert!(
            text(&listed).contains("source: custom"),
            "{}",
            text(&listed)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn status_set_previews_then_sets() {
        let server = site(Value::Null).await;
        Mock::given(method("PUT"))
            .and(path(STATE_PATH))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"contentState": in_progress_state()})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let call = |dry_run| {
            Parameters(ConfluenceStatusSetParams {
                id: "123".to_string(),
                name: Some("in progress".to_string()),
                dry_run,
                ..ConfluenceStatusSetParams::default()
            })
        };
        let preview = JiraiyaServer::new()
            .confluence_status_set(call(true))
            .await
            .unwrap();
        let preview = text(&preview);
        assert!(
            preview.contains(
                "method: PUT\npath: /wiki/rest/api/content/123/state?status=current\nbody:\n  \
                 id: 11"
            ),
            "{preview}"
        );
        let done = JiraiyaServer::new()
            .confluence_status_set(call(false))
            .await
            .unwrap();
        assert_eq!(
            text(&done),
            "Set the status of page 123 (Plan) to \"In progress\" (#2684ff)."
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_change_that_does_nothing_says_so() {
        let server = site(in_progress_state()).await;
        for (dry_run, expected) in [(false, "already has the status"), (true, "changed: false")] {
            let params = ConfluenceStatusSetParams {
                id: "123".to_string(),
                state_id: Some(11),
                dry_run,
                ..ConfluenceStatusSetParams::default()
            };
            let api = ConfluenceApi::new(
                crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "t")
                    .unwrap(),
            );
            let said = run_status_set(&api, &params, StateRequest::Id(11))
                .await
                .unwrap();
            assert!(said.contains(expected), "{said}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn status_clear_needs_confirmation_and_warns_when_it_overwrites() {
        let server = MockServer::start().await;
        mount_editor_draft(&server, "pages", "123", "Plan", &paragraph_body("Pending.")).await;
        mount_state_page(&server, "pages", "123", "current").await;
        mount_content_state(&server, "123", in_progress_state()).await;
        Mock::given(method("DELETE"))
            .and(path(STATE_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let call = |confirm, dry_run, overwrite_editor_draft| {
            Parameters(ConfluenceStatusClearParams {
                id: "123".to_string(),
                confirm,
                dry_run,
                overwrite_editor_draft,
                ..ConfluenceStatusClearParams::default()
            })
        };
        let server_ = JiraiyaServer::new();
        let error = server_
            .confluence_status_clear(call(false, false, false))
            .await
            .unwrap_err();
        assert!(error.message.contains("confirm: true"), "{}", error.message);
        let error = server_
            .confluence_status_clear(call(true, false, false))
            .await
            .unwrap_err();
        assert!(
            error.message.contains("set `overwrite_editor_draft: true`"),
            "{}",
            error.message
        );
        let preview = server_
            .confluence_status_clear(call(false, true, true))
            .await
            .unwrap();
        let preview = text(&preview);
        assert!(preview.contains("warnings:"), "{preview}");
        assert!(preview.contains("method: DELETE"), "{preview}");
        let done = server_
            .confluence_status_clear(call(true, false, true))
            .await
            .unwrap();
        let done = text(&done);
        assert!(done.starts_with("warning: the draft of page 123"), "{done}");
        assert!(done.contains("Removed the status"), "{done}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn status_set_refuses_parameters_before_any_credential() {
        let error = JiraiyaServer::new()
            .confluence_status_set(Parameters(ConfluenceStatusSetParams {
                id: "123".to_string(),
                ..ConfluenceStatusSetParams::default()
            }))
            .await
            .unwrap_err();
        assert!(
            error
                .message
                .contains("Give the status as `name` or `state_id`"),
            "{}",
            error.message
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn archive_needs_confirmation_and_previews_without_it() {
        let server = archive_site(finished()).await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let error = JiraiyaServer::new()
            .confluence_archive(Parameters(ConfluenceArchiveParams {
                page_ids: vec!["1".to_string()],
                ..ConfluenceArchiveParams::default()
            }))
            .await
            .unwrap_err();
        assert!(error.message.contains("confirm: true"), "{}", error.message);
        assert!(sent_requests(&server).await.is_empty());

        let preview = JiraiyaServer::new()
            .confluence_archive(Parameters(archive_params(true)))
            .await
            .unwrap();
        let preview = text(&preview);
        assert!(preview.contains("page 2 (Child 2)"), "{preview}");
        assert!(
            preview.contains(
                "method: POST\npath: /wiki/rest/api/content/archive\nbody:\n  pages:\n  - id: 1"
            ),
            "{preview}"
        );
        assert!(!sent_requests(&server)
            .await
            .iter()
            .any(|r| r.starts_with("POST ")));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn archive_waits_for_the_task_and_checks_the_pages() {
        let server = archive_site(finished()).await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let done = JiraiyaServer::new()
            .confluence_archive(Parameters(archive_params(false)))
            .await
            .unwrap();
        let done = text(&done);
        assert!(
            done.contains("task_id: \"9\"\npage_ids:\n  - \"1\"\narchived: true\ntask:"),
            "{done}"
        );
    }

    /// Runs a confirmed archive of page 1 against `server`, waiting as `wait`
    /// says in a call cancelled by `token`.
    async fn archive(
        server: &MockServer,
        wait: Option<(Duration, Duration)>,
        token: &CancellationToken,
    ) -> Result<String> {
        let api = ConfluenceApi::new(
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "t").unwrap(),
        );
        run_archive(
            &api,
            &archive_params(false),
            wait,
            &TaskCall::with_token(token.clone()),
        )
        .await
    }

    const FAST: Option<(Duration, Duration)> = Some((Duration::from_millis(1), Duration::ZERO));

    #[tokio::test]
    async fn archive_without_waiting_returns_the_task() {
        let server = archive_site(finished()).await;
        let yaml = archive(&server, None, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(yaml, "---\ntask_id: \"9\"\npage_ids:\n  - \"1\"");
    }

    #[tokio::test]
    async fn archiving_a_blog_post_fails_with_one_cause() {
        let server = MockServer::start().await;
        mount_state_page(&server, "blogposts", "1", "current").await;
        let error = archive(&server, None, &CancellationToken::new())
            .await
            .unwrap_err();
        // The 404 of the page lookup is not a second cause (#876).
        assert_eq!(
            format!("{error:#}"),
            "Nothing was archived: 1 is a blog post, not a page: only pages can be archived"
        );
    }

    #[tokio::test]
    async fn a_wait_that_fails_keeps_the_task_id() {
        let server = archive_site(json!({"id": "9", "finished": false})).await;
        let yaml = archive(&server, FAST, &CancellationToken::new())
            .await
            .unwrap();
        assert!(yaml.contains("task_id: \"9\""), "{yaml}");
        assert!(yaml.contains("waiting for it failed"), "{yaml}");
    }

    #[tokio::test]
    async fn a_cancelled_call_archives_nothing() {
        let server = archive_site(finished()).await;
        let token = CancellationToken::new();
        token.cancel();
        let error = archive(&server, FAST, &token).await.unwrap_err();
        assert!(
            error.is::<crate::atlassian::interrupt::Cancelled>(),
            "{error:#}"
        );
        assert!(!sent_requests(&server)
            .await
            .iter()
            .any(|r| r.starts_with("POST ")));
    }

    #[tokio::test]
    async fn a_call_cancelled_while_waiting_says_the_task_goes_on() {
        let server = archive_site(json!({"id": "9", "finished": false})).await;
        let token = CancellationToken::new();
        let wait = Some((Duration::from_millis(5), Duration::from_secs(30)));
        let (yaml, ()) = tokio::join!(archive(&server, wait, &token), async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            token.cancel();
        });
        let yaml = yaml.unwrap();
        assert!(yaml.contains("so jiraiya stopped waiting"), "{yaml}");
    }

    #[test]
    fn the_cap_cuts_only_the_task_of_an_archive() {
        use crate::mcp::truncate::capping::{cap_responses_at, cut_answer, texts};

        let _cap = cap_responses_at(4);
        let record = "task_id: \"9\"\npage_ids:\n  - \"1\"\n";
        let yaml = format!("{record}task:\n  id: \"9\"\n");
        let answer = cut_answer(&archive_result(false, yaml));
        assert!(answer.starts_with(record), "{answer}");
        assert!(!answer.contains("task:\n"), "{answer}");
        // Without a finished task the whole answer is the record.
        assert_eq!(texts(&archive_result(false, record.into())), [record]);
        // A dry run wrote nothing, and is capped as a read is.
        let preview = cut_answer(&archive_result(true, record.into()));
        assert!(preview.starts_with("task"), "{preview}");
        assert!(!preview.contains("page_ids"), "{preview}");
    }
}
